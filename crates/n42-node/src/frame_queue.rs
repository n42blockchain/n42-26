//! Admitted native frames queued for block building, outside the pool.
//!
//! With `N42_FRAME_QUEUE=1` (and `N42_FRAME_REF_BLOCKS=1`, which keeps the
//! frames) an admitted native frame is not inserted into the transaction
//! pool. It waits here, in arrival order, and the builder takes whole frames
//! from the front. Each canonical block then marks its transactions as mined.
//!
//! The pool costs a per-transaction insert on every node and, after each
//! block, a removal pass that holds the pool lock while the next leader is
//! waiting to build. The queue does one lock per frame on the way in and one
//! per block on the way out.
//!
//! Transactions that wait here are not visible to pool RPCs. The builder
//! still executes every one of them and skips what does not fit; a frame
//! that is not used up within the time to live is dropped.

use crate::native_pool::N42PooledTransaction;
use alloy_primitives::{Address, B256, map::B256HashMap, map::B256HashSet};
use n42_tx_types::FrameStore;
use reth_transaction_pool::{
    BestTransactions, ValidPoolTransaction, error::InvalidPoolTransactionError,
};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

/// Whether native frames bypass the pool (`N42_FRAME_QUEUE=1`). Needs the
/// frame store, which ingest fills only with `N42_FRAME_REF_BLOCKS=1`.
pub fn frame_queue_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("N42_FRAME_QUEUE").is_ok_and(|v| v == "1")
            && n42_tx_types::frame_ref_blocks_enabled()
    })
}

/// A queued transaction in the form the builder consumes.
pub type QueuedTx = Arc<ValidPoolTransaction<N42PooledTransaction>>;

/// Blocks whose transactions are remembered when no held frame named them,
/// so a frame that arrives after its block is not queued again.
const EARLY_BLOCKS: usize = 64;

/// Canonical blocks whose removed transactions are kept so a reorg can put
/// them back.
const RECENT_BLOCKS: usize = 8;

/// Frames handed to a builder per lock.
const WALK_FRAMES: usize = 64;

/// Frames walked per hold of the queue lock when several threads walk them.
const SPLIT_FRAMES: usize = 256;

/// Transactions marked mined per hold of the queue lock.
const MARK_CHUNK: usize = 4096;

/// The switch that times the holds of the queue's lock.
const LOCK_TIMES: &str = "N42_QUEUE_LOCK_TIMES";

/// Why this node must not start with `N42_QUEUE_LOCK_TIMES=1`,
/// `N42_STORE_PARTS=1` or `N42_BENCH_NO_POOL_MAINTENANCE=1`, or `None` when it
/// may (or all are off): bench-only switches, never on a Profile-1 genesis.
pub fn lock_refusal(profile1_node: bool) -> Option<String> {
    lock_refusal_from(profile1_node, |name| std::env::var(name).ok())
}

fn lock_refusal_from(
    profile1_node: bool,
    var: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let on = |name: &str| var(name).as_deref() == Some("1");
    let switch = [
        LOCK_TIMES,
        n42_tx_types::frame_store::STORE_PARTS,
        crate::pool::NO_MAINTENANCE,
    ]
    .into_iter()
    .find(|switch| on(switch))?;
    if !on("N42_BENCH_UNSAFE") {
        return Some(format!(
            "{switch} refused: a bench-only switch; set N42_BENCH_UNSAFE=1"
        ));
    }
    profile1_node.then(|| format!("{switch} refused: the genesis is Profile 1"))
}

/// Built blocks whose walk frontier is kept for a child build.
const FRONTIERS: usize = 8;

/// Drops `value` on a thread of its own (freeing a block's transactions).
fn drop_off_lock<T: Send + 'static>(value: T) {
    if let Err(error) = std::thread::Builder::new()
        .name("frame-drop".into())
        .spawn(move || drop(value))
    {
        tracing::debug!(target: "n42::payload", %error, "frame-drop thread not started");
    }
}

/// A place in the queue's walk order: frame sequence, position in the frame.
pub type QueuePosition = (u64, u32);

/// What a build walking the queue handed out, in order: hash and place.
pub type WalkRecord = Arc<Mutex<Vec<(B256, QueuePosition)>>>;

struct Entry {
    root: B256,
    /// `None` once mined.
    transactions: Vec<Option<QueuedTx>>,
    left: usize,
    admitted: Instant,
}

/// A transaction a canonical block took out of the queue.
struct Taken {
    sequence: u64,
    root: B256,
    position: u32,
    /// Transactions in the frame, to rebuild an entry that was used up.
    frame_len: u32,
    admitted: Instant,
    tx: QueuedTx,
}

/// Identifies a block's transaction list without hashing it: the count and
/// the first and last transaction hash. Header fields are not used because
/// the proposal header is finalized after the block is built.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BlockMark {
    count: usize,
    first: B256,
    last: B256,
}

impl BlockMark {
    fn of(hashes: &[B256]) -> Self {
        Self {
            count: hashes.len(),
            first: hashes.first().copied().unwrap_or_default(),
            last: hashes.last().copied().unwrap_or_default(),
        }
    }
}

#[derive(Default)]
struct Inner {
    /// Frames by arrival sequence.
    entries: BTreeMap<u64, Entry>,
    by_root: B256HashMap<u64>,
    next: u64,
    /// Transactions not yet mined.
    pending: usize,
    /// Highest canonical block applied.
    tip: u64,
    /// Mined transactions that no held frame named, by block.
    early: VecDeque<(u64, Vec<B256>)>,
    early_set: B256HashSet,
    /// What the latest canonical blocks took, by block number.
    recent: VecDeque<(u64, Vec<Taken>)>,
    /// Blocks already applied, by number, with a mark of their content. A
    /// block this node built is applied when it is built; its canonical
    /// notification then finds the same mark and has nothing left to do.
    applied_marks: VecDeque<(u64, BlockMark)>,
}

/// Who takes the queue's lock, as [`LockTimes`] counts it.
#[derive(Clone, Copy, Debug)]
enum Holder {
    Push,
    Mark,
    Walk,
}

/// How long the queue's lock was held, by holder, in nanoseconds since the
/// start (`N42_QUEUE_LOCK_TIMES=1`, off by default). What reverts, frontiers
/// and waits for a block hold is not counted.
#[derive(Default)]
struct LockTimes([std::sync::atomic::AtomicU64; 3]);

impl LockTimes {
    fn now(&self) -> [u64; 3] {
        std::array::from_fn(|i| self.0[i].load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// What walks waited for the queue's lock and, of the time they waited, what
/// each holder held it for. A hold that had begun before the wait counts
/// whole, so the three can exceed the wait by one hold a wait.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LockWait {
    pub(crate) waited: Duration,
    pub(crate) push: Duration,
    pub(crate) mark: Duration,
    pub(crate) walk: Duration,
    /// Times the lock was asked for.
    pub(crate) walks: u32,
}

/// The queue's lock, held; its hold is counted when it is given back.
struct Held<'a> {
    inner: parking_lot::MutexGuard<'a, Inner>,
    timed: Option<(&'a LockTimes, Holder, Instant)>,
}

impl Held<'_> {
    fn count(&self) {
        if let Some((times, holder, since)) = &self.timed {
            times.0[*holder as usize].fetch_add(
                since.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// Hands the lock to a waiter, if there is one, and takes it again.
    fn bump(&mut self) {
        self.count();
        parking_lot::MutexGuard::bump(&mut self.inner);
        if let Some((_, _, since)) = &mut self.timed {
            *since = Instant::now();
        }
    }
}

impl std::ops::Deref for Held<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.inner
    }
}

impl std::ops::DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        &mut self.inner
    }
}

impl Drop for Held<'_> {
    // Before the lock is given back, so the next holder finds it counted.
    fn drop(&mut self) {
        self.count();
    }
}

/// Frames waiting to be built, in arrival order.
pub struct FrameQueue {
    /// A fair lock (parking_lot): `mark_mined` hands it on between chunks.
    inner: parking_lot::Mutex<Inner>,
    applied: parking_lot::Condvar,
    /// Built blocks, by number and transactions root, whose transactions
    /// were exactly the first ones a walk handed out: the place after the
    /// last. A child build starts its walk there instead of waiting for the
    /// block to be applied (`mark_mined` of a full block is ~35 ms). Apart
    /// from `inner`, so the child does not queue behind a marking.
    frontiers: parking_lot::Mutex<VecDeque<((u64, B256), QueuePosition)>>,
    /// `Inner::pending` as of the last change, read without the lock.
    pending_now: std::sync::atomic::AtomicUsize,
    time_to_live: Duration,
    /// Set when the holds of `inner` are timed.
    lock_times: Option<LockTimes>,
}

impl std::fmt::Debug for FrameQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameQueue").finish_non_exhaustive()
    }
}

impl FrameQueue {
    /// A queue that drops a frame not used up within `time_to_live`.
    pub fn new(time_to_live: Duration) -> Self {
        Self {
            inner: parking_lot::Mutex::new(Inner::default()),
            applied: parking_lot::Condvar::new(),
            frontiers: parking_lot::Mutex::new(VecDeque::new()),
            pending_now: std::sync::atomic::AtomicUsize::new(0),
            time_to_live,
            lock_times: None,
        }
    }

    /// The same queue with the holds of its lock timed.
    fn timed(mut self) -> Self {
        self.lock_times = Some(LockTimes::default());
        self
    }

    /// The process-wide queue; `N42_FRAME_QUEUE_TTL_SECS` (default 120).
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<FrameQueue> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            let seconds = std::env::var("N42_FRAME_QUEUE_TTL_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(120);
            let queue = Self::new(Duration::from_secs(seconds.max(1)));
            if std::env::var(LOCK_TIMES).is_ok_and(|v| v == "1") {
                queue.timed()
            } else {
                queue
            }
        })
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Inner> {
        self.inner.lock()
    }

    /// [`Self::lock`], its hold counted for `holder` when holds are timed.
    fn lock_as(&self, holder: Holder) -> Held<'_> {
        let inner = self.inner.lock();
        let timed = self
            .lock_times
            .as_ref()
            .map(|times| (times, holder, Instant::now()));
        Held { inner, timed }
    }

    /// [`Self::lock_as`] a walk, the wait for it added to `wait` when holds
    /// are timed.
    fn lock_walk(&self, wait: &mut LockWait) -> Held<'_> {
        let Some(times) = &self.lock_times else {
            return self.lock_as(Holder::Walk);
        };
        let (before, asked) = (times.now(), Instant::now());
        let held = self.lock_as(Holder::Walk);
        wait.waited += asked.elapsed();
        let after = times.now();
        let of =
            |holder: Holder| Duration::from_nanos(after[holder as usize] - before[holder as usize]);
        wait.push += of(Holder::Push);
        wait.mark += of(Holder::Mark);
        wait.walk += of(Holder::Walk);
        wait.walks += 1;
        held
    }

    /// Whether the holds of the queue's lock are timed.
    pub(crate) fn times_its_lock(&self) -> bool {
        self.lock_times.is_some()
    }

    /// Publishes `inner.pending` for [`Self::pending`]; called under the
    /// lock after every change of it.
    fn publish_pending(&self, inner: &Inner) {
        self.pending_now
            .store(inner.pending, std::sync::atomic::Ordering::Relaxed);
    }

    /// Queues a frame the caller has just put into `store`, with its
    /// transactions in frame order. A transaction that `store` files under
    /// another frame, or that a block already mined, is left out. Returns the
    /// number queued.
    pub fn push(&self, store: &FrameStore, root: B256, transactions: Vec<QueuedTx>) -> usize {
        let hashes: Vec<B256> = transactions.iter().map(|tx| *tx.hash()).collect();
        let mut inner = self.lock_as(Holder::Push);
        // Located under the queue lock: `mark_mined` locates under the same
        // lock, so one of the two always sees the other's effect.
        let located = store.locate_all(&hashes);
        self.push_locked(&mut inner, root, transactions, &hashes, located)
    }

    /// [`Self::push`] with the places `store` gave the transactions when the
    /// caller inserted the frame (`FrameStore::insert_located`), so the
    /// queue lock is not held for a store lookup (`N42_PUSH_LOCATED=1`, off
    /// by default). A transaction keeps the place its first frame gave it
    /// while that frame is held, so the places are the ones a lookup under
    /// the lock would return; a frame that has left `store` in between is
    /// looked up here, as [`Self::push`] does. What `mark_mined` decides
    /// depends only on the queue, which is still read and changed under its
    /// lock.
    pub fn push_located(
        &self,
        store: &FrameStore,
        root: B256,
        transactions: Vec<QueuedTx>,
        located: n42_tx_types::Located,
    ) -> usize {
        let hashes: Vec<B256> = transactions.iter().map(|tx| *tx.hash()).collect();
        let asked = Instant::now();
        let mut inner = self.lock_as(Holder::Push);
        crate::ingest::record_phase("push_wait", asked.elapsed());
        let places = if store.still_filed(&located) {
            located.places
        } else {
            store.locate_all(&hashes)
        };
        self.push_locked(&mut inner, root, transactions, &hashes, places)
    }

    fn push_locked(
        &self,
        inner: &mut Inner,
        root: B256,
        transactions: Vec<QueuedTx>,
        hashes: &[B256],
        located: Vec<Option<(B256, u32)>>,
    ) -> usize {
        if inner.by_root.contains_key(&root) {
            return 0;
        }
        let now = Instant::now();
        while let Some(first) = inner.entries.first_entry() {
            if now.duration_since(first.get().admitted) < self.time_to_live {
                break;
            }
            let expired = first.remove();
            inner.by_root.remove(&expired.root);
            inner.pending -= expired.left;
            metrics::counter!("n42_frame_queue_expired_transactions_total")
                .increment(expired.left as u64);
        }
        let mut left = 0;
        let transactions: Vec<Option<QueuedTx>> = transactions
            .into_iter()
            .zip(hashes.iter().zip(located))
            .enumerate()
            .map(|(position, (tx, (hash, located)))| {
                let here = located == Some((root, position as u32));
                (here && !inner.early_set.contains(hash)).then(|| {
                    left += 1;
                    tx
                })
            })
            .collect();
        if left == 0 {
            self.publish_pending(inner);
            return 0;
        }
        let sequence = inner.next;
        inner.next += 1;
        inner.pending += left;
        self.publish_pending(inner);
        inner.by_root.insert(root, sequence);
        inner.entries.insert(
            sequence,
            Entry {
                root,
                transactions,
                left,
                admitted: now,
            },
        );
        left
    }

    /// Marks a canonical block's transactions as mined and records the block
    /// as applied. Blocks must be reported in chain order.
    pub fn mark_mined(&self, store: &FrameStore, number: u64, hashes: &[B256]) {
        let mark = BlockMark::of(hashes);
        let mut inner = self.lock_as(Holder::Mark);
        match inner
            .applied_marks
            .iter()
            .rev()
            .find(|(applied, _)| *applied == number)
            .map(|(_, applied)| *applied == mark)
        {
            // Applied when it was built.
            Some(true) => return,
            // Another block took this height: give back what the first took.
            Some(false) => {
                Self::revert_locked(&mut inner, number);
                self.publish_pending(&inner);
                metrics::counter!("n42_frame_queue_replaced_blocks_total").increment(1);
            }
            None => {}
        }
        inner.applied_marks.push_back((number, mark));
        while inner.applied_marks.len() > RECENT_BLOCKS {
            inner.applied_marks.pop_front();
        }
        let located = store.locate_all(hashes);
        // This block's records exist from the start, so a revert while the
        // chunks below run finds what was taken so far.
        inner.early.push_back((number, Vec::new()));
        inner.recent.push_back((number, Vec::new()));
        while inner.recent.len() > RECENT_BLOCKS {
            // A full block's taken transactions: freeing them is ~10-20 ms,
            // not to be spent under the queue lock.
            drop_off_lock(inner.recent.pop_front());
        }
        while inner.early.len() > EARLY_BLOCKS {
            if let Some((_, old)) = inner.early.pop_front() {
                for hash in old {
                    inner.early_set.remove(&hash);
                }
            }
        }
        // In chunks, the lock released between them: a full block is ~190k
        // transactions (~25 ms under one lock), and a child build on its
        // frontier, a walk or a frame push should not wait for all of it.
        let mut chunks = hashes.iter().zip(located).peekable();
        while chunks.peek().is_some() {
            let mut early = Vec::new();
            let mut taken = Vec::new();
            for (hash, located) in chunks.by_ref().take(MARK_CHUNK) {
                let Some((root, position)) = located else {
                    early.push(*hash);
                    continue;
                };
                let Some(sequence) = inner.by_root.get(&root).copied() else {
                    // Held by the store but not queued yet: the frame's push is
                    // about to run and must not queue this transaction.
                    early.push(*hash);
                    continue;
                };
                let Some(entry) = inner.entries.get_mut(&sequence) else {
                    continue;
                };
                let Some(tx) = entry
                    .transactions
                    .get_mut(position as usize)
                    .and_then(Option::take)
                else {
                    continue;
                };
                taken.push(Taken {
                    sequence,
                    root,
                    position,
                    frame_len: entry.transactions.len() as u32,
                    admitted: entry.admitted,
                    tx,
                });
                entry.left -= 1;
                let used_up = entry.left == 0;
                inner.pending -= 1;
                if used_up {
                    inner.entries.remove(&sequence);
                    inner.by_root.remove(&root);
                }
            }
            inner.early_set.extend(early.iter().copied());
            if let Some((_, block)) = inner.early.iter_mut().rev().find(|(n, _)| *n == number) {
                block.extend(early);
            }
            if let Some((_, block)) = inner.recent.iter_mut().rev().find(|(n, _)| *n == number) {
                block.extend(taken);
            }
            self.publish_pending(&inner);
            if chunks.peek().is_some() {
                // Fair hand-over: a waiting walk, push or child gets the
                // lock before the next chunk.
                inner.bump();
            }
        }
        inner.tip = inner.tip.max(number);
        drop(inner);
        self.applied.notify_all();
    }

    /// [`Self::mark_mined`] for a block this node built that is exactly the
    /// first transactions its walk handed out: `walked` holds each one's hash
    /// and place, so no lookup by hash is needed (a full block marks in a few
    /// ms instead of ~30 and holds the lock that much less, while the child
    /// walks on from the frontier). A place whose transaction is not the one
    /// named is left alone.
    pub fn mark_walked(&self, number: u64, walked: &[(B256, QueuePosition)]) {
        let hashes: Vec<B256> = walked.iter().map(|(hash, _)| *hash).collect();
        let mark = BlockMark::of(&hashes);
        let mut inner = self.lock_as(Holder::Mark);
        match inner
            .applied_marks
            .iter()
            .rev()
            .find(|(applied, _)| *applied == number)
            .map(|(_, applied)| *applied == mark)
        {
            Some(true) => return,
            Some(false) => {
                Self::revert_locked(&mut inner, number);
                self.publish_pending(&inner);
                metrics::counter!("n42_frame_queue_replaced_blocks_total").increment(1);
            }
            None => {}
        }
        inner.applied_marks.push_back((number, mark));
        while inner.applied_marks.len() > RECENT_BLOCKS {
            inner.applied_marks.pop_front();
        }
        inner.recent.push_back((number, Vec::new()));
        while inner.recent.len() > RECENT_BLOCKS {
            // A full block's taken transactions: freeing them is ~10-20 ms,
            // not to be spent under the queue lock.
            drop_off_lock(inner.recent.pop_front());
        }
        let mut chunks = walked.iter().peekable();
        while chunks.peek().is_some() {
            let mut taken = Vec::new();
            for (hash, (sequence, position)) in chunks.by_ref().take(MARK_CHUNK) {
                let Some(entry) = inner.entries.get_mut(sequence) else {
                    continue;
                };
                let Some(slot) = entry.transactions.get_mut(*position as usize) else {
                    continue;
                };
                if slot.as_ref().is_none_or(|tx| tx.hash() != hash) {
                    continue;
                }
                let Some(tx) = slot.take() else {
                    continue;
                };
                let root = entry.root;
                taken.push(Taken {
                    sequence: *sequence,
                    root,
                    position: *position,
                    frame_len: entry.transactions.len() as u32,
                    admitted: entry.admitted,
                    tx,
                });
                entry.left -= 1;
                let used_up = entry.left == 0;
                inner.pending -= 1;
                if used_up {
                    inner.entries.remove(sequence);
                    inner.by_root.remove(&root);
                }
            }
            if let Some((_, block)) = inner.recent.iter_mut().rev().find(|(n, _)| *n == number) {
                block.extend(taken);
            }
            self.publish_pending(&inner);
            if chunks.peek().is_some() {
                inner.bump();
            }
        }
        inner.tip = inner.tip.max(number);
        drop(inner);
        self.applied.notify_all();
    }

    /// Puts back what canonical block `number` took, after a reorg removed
    /// that block from the chain. Only the latest blocks can be put back.
    pub fn revert_mined(&self, number: u64) {
        let mut inner = self.lock();
        Self::revert_locked(&mut inner, number);
        self.publish_pending(&inner);
    }

    /// Gives back what every block at `number` or above took. A build at
    /// `number` replaces whatever was built there before and everything
    /// built on it (a parent view that failed, its child built ahead): their
    /// transactions return to their places, so the new walk offers each
    /// sender's next nonce first, not a later one. Returns how many heights
    /// were given back.
    pub fn revert_from(&self, number: u64) -> usize {
        let mut inner = self.lock();
        let mut heights: Vec<u64> = inner
            .applied_marks
            .iter()
            .map(|(height, _)| *height)
            .chain(inner.recent.iter().map(|(height, _)| *height))
            .chain(inner.early.iter().map(|(height, _)| *height))
            .filter(|height| *height >= number)
            .collect();
        heights.sort_unstable();
        heights.dedup();
        // Highest first, like a reorg unwinding.
        for height in heights.iter().rev() {
            Self::revert_locked(&mut inner, *height);
        }
        if !heights.is_empty() {
            self.publish_pending(&inner);
            metrics::counter!("n42_frame_queue_stale_heights_reverted_total").increment(heights.len() as u64);
        }
        heights.len()
    }

    fn revert_locked(inner: &mut Inner, number: u64) {
        inner.applied_marks.retain(|(applied, _)| *applied != number);
        let mut restored = 0usize;
        while let Some(at) = inner.recent.iter().rposition(|(n, _)| *n == number) {
            let Some((_, taken)) = inner.recent.remove(at) else {
                break;
            };
            for taken in taken {
                let entry = inner
                    .entries
                    .entry(taken.sequence)
                    .or_insert_with(|| Entry {
                        root: taken.root,
                        transactions: vec![None; taken.frame_len as usize],
                        left: 0,
                        admitted: taken.admitted,
                    });
                inner.by_root.insert(taken.root, taken.sequence);
                if let Some(slot) = entry.transactions.get_mut(taken.position as usize)
                    && slot.is_none()
                {
                    *slot = Some(taken.tx);
                    entry.left += 1;
                    restored += 1;
                }
            }
        }
        inner.pending += restored;
        while let Some(at) = inner.early.iter().rposition(|(n, _)| *n == number) {
            if let Some((_, hashes)) = inner.early.remove(at) {
                for hash in hashes {
                    inner.early_set.remove(&hash);
                }
            }
        }
        metrics::counter!("n42_frame_queue_restored_transactions_total").increment(restored as u64);
    }

    /// Records that block `number` with `transactions_root` took exactly the
    /// first transactions of a walk, up to (not including) `frontier`.
    pub fn set_frontier(&self, number: u64, transactions_root: B256, frontier: QueuePosition) {
        let mut frontiers = self.frontiers.lock();
        frontiers.retain(|(key, _)| *key != (number, transactions_root));
        frontiers.push_back(((number, transactions_root), frontier));
        while frontiers.len() > FRONTIERS {
            frontiers.pop_front();
        }
        drop(frontiers);
        // Through `inner`, so a waiter between its check and its sleep is
        // not missed.
        drop(self.lock());
        self.applied.notify_all();
    }

    fn frontier(&self, number: u64, transactions_root: B256) -> Option<QueuePosition> {
        self.frontiers
            .lock()
            .iter()
            .rev()
            .find(|(key, _)| *key == (number, transactions_root))
            .map(|(_, at)| *at)
    }

    /// Waits, like [`Self::wait_applied`], until the parent block is applied
    /// or a frontier for it is recorded; a recorded frontier is returned at
    /// once, without the queue lock. Returns whether the parent was applied
    /// and the frontier to start the child's walk at, if there is one.
    pub fn wait_parent(
        &self,
        number: u64,
        transactions_root: B256,
        timeout: Duration,
    ) -> (bool, Option<QueuePosition>) {
        if let Some(frontier) = self.frontier(number, transactions_root) {
            return (false, Some(frontier));
        }
        let mut inner = self.lock();
        self.applied.wait_while_for(
            &mut inner,
            |inner| {
                inner.tip < number
                    && inner.pending > 0
                    && self.frontier(number, transactions_root).is_none()
            },
            timeout,
        );
        let applied = inner.tip >= number || inner.pending == 0;
        drop(inner);
        (applied, self.frontier(number, transactions_root))
    }

    /// Waits until block `number` has been applied, the queue is empty, or
    /// `timeout` passes. A builder calls this for its parent so it does not
    /// offer transactions the parent already included.
    pub fn wait_applied(&self, number: u64, timeout: Duration) -> bool {
        let mut inner = self.lock();
        self.applied.wait_while_for(
            &mut inner,
            |inner| inner.tip < number && inner.pending > 0,
            timeout,
        );
        inner.tip >= number || inner.pending == 0
    }

    /// Transactions not yet mined.
    pub fn pending(&self) -> usize {
        self.pending_now.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Unmined transactions of up to `WALK_FRAMES` frames from `cursor` on,
    /// with their places, and the cursor for the next call. Empty when no
    /// frame is left.
    pub(crate) fn walk(
        &self,
        cursor: QueuePosition,
        wait: &mut LockWait,
    ) -> (Vec<(QueuePosition, QueuedTx)>, QueuePosition) {
        let inner = self.lock_walk(wait);
        let mut transactions = Vec::new();
        let mut next = cursor;
        for (&sequence, entry) in inner.entries.range(cursor.0..).take(WALK_FRAMES) {
            let from = if sequence == cursor.0 {
                cursor.1 as usize
            } else {
                0
            };
            transactions.extend(entry.transactions.iter().enumerate().skip(from).filter_map(
                |(position, tx)| {
                    tx.as_ref()
                        .map(|tx| ((sequence, position as u32), tx.clone()))
                },
            ));
            next = (sequence + 1, 0);
        }
        (transactions, next)
    }

    /// [`Self::walk`] with the frames' handles copied by the threads of
    /// `pool`, one list a frame, in the queue's order. Takes no more frames
    /// than are needed for `wanted` transactions. `pool` must run nothing
    /// that takes this queue's lock.
    #[allow(clippy::type_complexity)]
    pub(crate) fn walk_split(
        &self,
        cursor: QueuePosition,
        wanted: usize,
        pool: &rayon::ThreadPool,
        wait: &mut LockWait,
    ) -> (Vec<Vec<(QueuePosition, QueuedTx)>>, QueuePosition) {
        use rayon::prelude::*;
        let inner = self.lock_walk(wait);
        let mut frames = Vec::new();
        let mut next = cursor;
        let mut held = 0;
        for (&sequence, entry) in inner.entries.range(cursor.0..).take(SPLIT_FRAMES) {
            if held >= wanted {
                break;
            }
            let from = if sequence == cursor.0 {
                cursor.1 as usize
            } else {
                0
            };
            held += entry
                .left
                .min(entry.transactions.len().saturating_sub(from));
            frames.push((sequence, from, &entry.transactions));
            next = (sequence + 1, 0);
        }
        let walked = pool.install(|| {
            frames
                .par_iter()
                .map(|&(sequence, from, transactions)| {
                    transactions
                        .iter()
                        .enumerate()
                        .skip(from)
                        .filter_map(|(position, tx)| {
                            tx.as_ref()
                                .map(|tx| ((sequence, position as u32), tx.clone()))
                        })
                        .collect()
                })
                .collect()
        });
        (walked, next)
    }

    /// Whether the unmined transactions from `start` up to `end` are those of
    /// `handed`, at the same places: nothing in between was mined or given
    /// back since they were walked. Reads the places only.
    pub(crate) fn holds_exactly(
        &self,
        start: QueuePosition,
        end: QueuePosition,
        handed: &[(B256, QueuePosition)],
    ) -> bool {
        if end < start {
            return false;
        }
        let inner = self.lock();
        let held = inner
            .entries
            .range(start.0..=end.0)
            .flat_map(|(&sequence, entry)| {
                entry
                    .transactions
                    .iter()
                    .enumerate()
                    .filter(|(_, tx)| tx.is_some())
                    .map(move |(position, _)| (sequence, position as u32))
            })
            .filter(|at| *at >= start && *at < end);
        held.eq(handed.iter().map(|(_, at)| *at))
    }
}

type Rest = Box<dyn BestTransactions<Item = QueuedTx>>;

/// Queued frames in arrival order, then the pool's own order.
///
/// `rest` builds the pool iterator; it is called only once the queue is
/// used up.
pub struct QueuedFrameTransactions<R> {
    queue: &'static FrameQueue,
    cursor: QueuePosition,
    current: VecDeque<(QueuePosition, QueuedTx)>,
    record: Option<WalkRecord>,
    /// What was handed out, moved into `record` when the walk is dropped.
    handed: Vec<(B256, QueuePosition)>,
    rest_factory: Option<R>,
    rest: Option<Rest>,
    invalid_senders: HashSet<Address>,
    skip_blobs: bool,
    no_updates: bool,
    /// Time spent in `FrameQueue::walk`, logged when the walk is dropped.
    walk_time: std::time::Duration,
}

impl<R: FnOnce() -> Rest> QueuedFrameTransactions<R> {
    pub fn new(queue: &'static FrameQueue, rest: R) -> Self {
        Self::starting_at(queue, (0, 0), None, rest)
    }

    /// A walk from `start` on (a parent's frontier), recording what it hands
    /// out into `record` when given.
    pub fn starting_at(
        queue: &'static FrameQueue,
        start: QueuePosition,
        record: Option<WalkRecord>,
        rest: R,
    ) -> Self {
        Self {
            queue,
            cursor: start,
            current: VecDeque::new(),
            record,
            handed: Vec::new(),
            rest_factory: Some(rest),
            rest: None,
            invalid_senders: HashSet::new(),
            skip_blobs: false,
            no_updates: false,
            walk_time: std::time::Duration::ZERO,
        }
    }

    fn next_from_rest(&mut self) -> Option<QueuedTx> {
        if self.rest.is_none() {
            let mut rest = (self.rest_factory.take()?)();
            rest.set_skip_blobs(self.skip_blobs);
            if self.no_updates {
                rest.no_updates();
            }
            self.rest = Some(rest);
        }
        self.rest.as_mut()?.next()
    }
}

impl<R> QueuedFrameTransactions<R> {
    /// Takes `handed` as already handed out by this walk (a prefix collected
    /// ahead of it); the walk itself starts after them.
    pub(crate) fn with_handed(mut self, handed: Vec<(B256, QueuePosition)>) -> Self {
        if let Some(&(_, at)) = handed.last() {
            crate::prefix_ahead::note_handed(at);
        }
        self.handed = handed;
        self
    }
}

impl<R: FnOnce() -> Rest> Iterator for QueuedFrameTransactions<R> {
    type Item = QueuedTx;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while let Some((at, tx)) = self.current.pop_front() {
                if self.invalid_senders.is_empty()
                    || !self.invalid_senders.contains(tx.sender_ref())
                {
                    if self.record.is_some() {
                        self.handed.push((*tx.hash(), at));
                        crate::prefix_ahead::note_handed(at);
                    }
                    return Some(tx);
                }
            }
            let walk_started = std::time::Instant::now();
            let (transactions, cursor) = self.queue.walk(self.cursor, &mut LockWait::default());
            self.walk_time += walk_started.elapsed();
            if cursor == self.cursor {
                break;
            }
            self.cursor = cursor;
            self.current.extend(transactions);
        }
        loop {
            let tx = self.next_from_rest()?;
            if !self.invalid_senders.contains(tx.sender_ref()) {
                return Some(tx);
            }
        }
    }
}

impl<R> Drop for QueuedFrameTransactions<R> {
    fn drop(&mut self) {
        if !self.walk_time.is_zero() {
            metrics::histogram!("n42_frame_queue_walk_ms")
                .record(self.walk_time.as_secs_f64() * 1000.0);
        }
        if let Some(record) = &self.record {
            *record.lock().unwrap_or_else(PoisonError::into_inner) =
                std::mem::take(&mut self.handed);
        }
    }
}

/// The place after a block's last transaction when the block's
/// transactions, in order, are exactly the first ones a walk handed out.
pub fn frontier_of(handed: &[(B256, QueuePosition)], block: &[B256]) -> Option<QueuePosition> {
    if block.is_empty() || handed.len() < block.len() {
        return None;
    }
    let same = handed
        .iter()
        .zip(block)
        .all(|((handed, _), included)| handed == included);
    let (_, (sequence, position)) = handed[block.len() - 1];
    same.then_some((sequence, position + 1))
}

impl<R: FnOnce() -> Rest + Send> BestTransactions for QueuedFrameTransactions<R> {
    fn mark_invalid(&mut self, tx: &Self::Item, kind: InvalidPoolTransactionError) {
        self.invalid_senders.insert(tx.sender());
        if let Some(rest) = self.rest.as_mut() {
            rest.mark_invalid(tx, kind);
        }
    }

    fn no_updates(&mut self) {
        self.no_updates = true;
        if let Some(rest) = self.rest.as_mut() {
            rest.no_updates();
        }
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.skip_blobs = skip_blobs;
        if let Some(rest) = self.rest.as_mut() {
            rest.set_skip_blobs(skip_blobs);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_consensus::{TxLegacy, transaction::Recovered};
    use alloy_primitives::{Bytes, Signature, TxKind, U256};
    use n42_tx_types::N42TxEnvelope;
    use reth_transaction_pool::{
        PoolTransaction, TransactionOrigin,
        identifier::{SenderId, TransactionId},
    };

    pub(crate) fn tx(sender: u8, nonce: u64) -> QueuedTx {
        let signed = alloy_consensus::SignableTransaction::into_signed(
            TxLegacy {
                chain_id: Some(1),
                nonce,
                gas_price: 1,
                gas_limit: 21_000,
                to: TxKind::Call(Address::repeat_byte(0xee)),
                value: U256::from(1),
                input: Bytes::new(),
            },
            Signature::new(U256::from(sender), U256::from(nonce + 1), false),
        );
        let from = Address::repeat_byte(sender);
        Arc::new(ValidPoolTransaction {
            transaction: N42PooledTransaction::try_from_consensus(Recovered::new_unchecked(
                N42TxEnvelope::from(alloy_consensus::EthereumTxEnvelope::<
                    alloy_consensus::TxEip4844,
                >::Legacy(signed)),
                from,
            ))
            .unwrap(),
            transaction_id: TransactionId::new(SenderId::from(sender as u64), nonce),
            propagate: false,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    fn admit(store: &FrameStore, queue: &FrameQueue, seed: u8, txs: &[QueuedTx]) -> B256 {
        let root = B256::repeat_byte(seed);
        let hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();
        let bytes = hashes
            .iter()
            .map(|h| Bytes::copy_from_slice(&h[..]))
            .collect();
        store.insert(root, bytes, hashes);
        queue.push(store, root, txs.to_vec());
        root
    }

    fn leak(queue: FrameQueue) -> &'static FrameQueue {
        Box::leak(Box::new(queue))
    }

    fn drain(queue: &'static FrameQueue) -> Vec<B256> {
        QueuedFrameTransactions::new(queue, || {
            reth_transaction_pool::noop::NoopTransactionPool::<N42PooledTransaction>::new()
                .best_transactions()
        })
        .map(|tx| *tx.hash())
        .collect()
    }

    use reth_transaction_pool::TransactionPool;

    #[test]
    fn frames_are_offered_in_arrival_order_until_mined() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let first = [tx(1, 0), tx(1, 1)];
        let second = [tx(2, 0)];
        admit(&store, queue, 1, &first);
        admit(&store, queue, 2, &second);
        assert_eq!(queue.pending(), 3);
        assert_eq!(
            drain(queue),
            vec![*first[0].hash(), *first[1].hash(), *second[0].hash()]
        );

        queue.mark_mined(&store, 1, &[*first[0].hash(), *second[0].hash()]);
        assert_eq!(queue.pending(), 1);
        assert_eq!(drain(queue), vec![*first[1].hash()]);

        // Marking twice changes nothing.
        queue.mark_mined(&store, 2, &[*first[0].hash()]);
        assert_eq!(queue.pending(), 1);
        queue.mark_mined(&store, 3, &[*first[1].hash()]);
        assert_eq!(queue.pending(), 0);
        assert!(drain(queue).is_empty());
    }

    #[test]
    fn a_failed_parent_and_its_child_built_ahead_give_their_transactions_back() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let sender = [tx(1, 0), tx(1, 1), tx(1, 2), tx(1, 3)];
        let other = [tx(2, 0), tx(2, 1)];
        admit(&store, queue, 1, &sender);
        admit(&store, queue, 2, &other);
        // Block 5 (the parent) takes nonce 0; block 6, its child built
        // ahead at the seal, takes nonces 1 and 2 and the other sender's 0.
        queue.mark_mined(&store, 5, &[*sender[0].hash()]);
        queue.mark_mined(&store, 6, &[*sender[1].hash(), *sender[2].hash(), *other[0].hash()]);
        assert_eq!(queue.pending(), 2);
        // Without giving them back, a new block 5's walk would offer nonce 3
        // after nonce 0 was taken away from it: a gap.
        assert_eq!(drain(queue), vec![*sender[3].hash(), *other[1].hash()]);

        // The parent's view failed; the next build is at height 5 again.
        assert_eq!(queue.revert_from(5), 2);
        assert_eq!(queue.pending(), 6);
        let offered = drain(queue);
        let all: Vec<B256> = sender.iter().chain(&other).map(|tx| *tx.hash()).collect();
        assert_eq!(offered, all, "every transaction back, each sender's nonces in order");

        // Nothing at or above the height is left to give back; a parent
        // below the height is untouched.
        assert_eq!(queue.revert_from(5), 0);
        queue.mark_mined(&store, 5, &[*sender[0].hash()]);
        assert_eq!(queue.revert_from(6), 0);
        assert_eq!(queue.pending(), 5);
        assert_eq!(drain(queue)[0], *sender[1].hash());
    }

    #[test]
    fn a_reorged_block_gives_its_transactions_back_in_their_place() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let first = [tx(1, 0), tx(1, 1)];
        let second = [tx(2, 0)];
        admit(&store, queue, 1, &first);
        admit(&store, queue, 2, &second);

        // Block 5 uses up the first frame; block 6 takes the second.
        queue.mark_mined(&store, 5, &[*first[0].hash(), *first[1].hash()]);
        queue.mark_mined(&store, 6, &[*second[0].hash()]);
        assert_eq!(queue.pending(), 0);

        queue.revert_mined(6);
        queue.revert_mined(5);
        assert_eq!(queue.pending(), 3);
        assert_eq!(
            drain(queue),
            vec![*first[0].hash(), *first[1].hash(), *second[0].hash()]
        );

        // Reverting again, or a block that took nothing, changes nothing.
        queue.revert_mined(5);
        queue.revert_mined(9);
        assert_eq!(queue.pending(), 3);

        // The block that replaces it takes them as usual.
        queue.mark_mined(&store, 5, &[*first[0].hash()]);
        assert_eq!(queue.pending(), 2);
    }

    #[test]
    fn a_block_applied_when_built_is_not_applied_again_and_can_be_replaced() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let first = [tx(1, 0), tx(1, 1)];
        let second = [tx(2, 0)];
        admit(&store, queue, 1, &first);
        admit(&store, queue, 2, &second);

        // The builder applies block 5 itself; the next build need not wait.
        let built = [*first[0].hash(), *first[1].hash()];
        queue.mark_mined(&store, 5, &built);
        assert!(queue.wait_applied(5, Duration::ZERO));
        assert_eq!(queue.pending(), 1);

        // Its canonical notification changes nothing.
        queue.mark_mined(&store, 5, &built);
        assert_eq!(queue.pending(), 1);

        // Another block at that height gives back what the first took.
        queue.mark_mined(&store, 5, &[*second[0].hash()]);
        assert_eq!(queue.pending(), 2);
        assert_eq!(drain(queue), vec![*first[0].hash(), *first[1].hash()]);
    }

    fn walk_from(
        queue: &'static FrameQueue,
        start: QueuePosition,
        take: usize,
    ) -> (Vec<B256>, Vec<(B256, QueuePosition)>) {
        let record = WalkRecord::default();
        let taken: Vec<B256> =
            QueuedFrameTransactions::starting_at(queue, start, Some(record.clone()), || {
                reth_transaction_pool::noop::NoopTransactionPool::<N42PooledTransaction>::new()
                    .best_transactions()
            })
            .take(take)
            .map(|tx| *tx.hash())
            .collect();
        let handed = record.lock().unwrap().clone();
        (taken, handed)
    }

    #[test]
    fn a_prefix_collected_ahead_is_what_the_walk_from_its_start_hands_out() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        admit(&store, queue, 31, &[tx(31, 0), tx(31, 1), tx(31, 2)]);
        admit(&store, queue, 32, &[tx(32, 0), tx(32, 1), tx(32, 2)]);
        // The parent took the first two; the next prefix starts after them.
        let (_, parent) = walk_from(queue, (0, 0), 2);
        let (sequence, position) = parent[1].1;
        let start = (sequence, position + 1);
        let params = crate::prefix_ahead::Params {
            gas_limit: 30_000_000,
            block_size_limit: Some(1 << 20),
            withdrawals_rlp_length: 0,
            beneficiary: Address::ZERO,
            max_txs: 3,
        };
        crate::prefix_ahead::spawn(queue, start, params);
        assert!(crate::prefix_ahead::take(queue, (sequence, position)).is_none());
        crate::prefix_ahead::spawn(queue, start, params);
        let collected = crate::prefix_ahead::take(queue, start).expect("collected from its start");
        let (walked, handed) = walk_from(queue, start, 3);
        let taken: Vec<B256> = collected.candidates.iter().map(|tx| *tx.hash()).collect();
        assert_eq!(taken, walked);
        assert_eq!(collected.handed, handed);
        assert!(collected.stopped.is_none());
        assert_eq!(collected.reserved_gas, 3 * 21_000);
        assert_eq!(collected.end(start), (handed[2].1.0, handed[2].1.1 + 1));
        // The walk after it goes on with the rest.
        let (rest, _) = walk_from(queue, collected.end(start), 10);
        assert_eq!(rest.len(), 1);
        // A block too small for the third: the prefix ends at it.
        let small = crate::prefix_ahead::Params {
            gas_limit: 2 * 21_000,
            ..params
        };
        crate::prefix_ahead::spawn(queue, start, small);
        let collected = crate::prefix_ahead::take(queue, start).unwrap();
        assert_eq!(collected.candidates.len(), 2);
        assert_eq!(
            collected.stopped.as_ref().map(|tx| *tx.hash()),
            Some(walked[2])
        );
        assert_eq!(collected.handed.len(), 3);
    }

    fn chain(chained: bool) -> &'static crate::prefix_ahead::Prefixes {
        Box::leak(Box::new(crate::prefix_ahead::Prefixes::new(chained, None)))
    }

    fn chain_params(max_txs: usize) -> crate::prefix_ahead::Params {
        crate::prefix_ahead::Params {
            gas_limit: 30_000_000,
            block_size_limit: Some(1 << 20),
            withdrawals_rlp_length: 0,
            beneficiary: Address::ZERO,
            max_txs,
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn hashes(collected: &crate::prefix_ahead::Collected) -> Vec<B256> {
        collected.candidates.iter().map(|tx| *tx.hash()).collect()
    }

    /// Frames of three, prefixes of two: each prefix taken is what the walk
    /// hands out, never more than two are held, and without the switch only
    /// the one asked for is.
    #[test]
    fn a_chain_of_prefixes_is_the_walk_and_holds_two_at_most() {
        for chained in [true, false] {
            let store = FrameStore::new(16);
            let queue = leak(FrameQueue::new(Duration::from_secs(60)));
            for frame in 40..46u8 {
                admit(
                    &store,
                    queue,
                    frame,
                    &[tx(frame, 0), tx(frame, 1), tx(frame, 2)],
                );
            }
            let (walked, _) = walk_from(queue, (0, 0), 18);
            let prefixes = chain(chained);
            let mut start = (0, 0);
            for round in 0..9 {
                prefixes.ask(queue, start, chain_params(2));
                let held = if chained { 2 } else { 1 };
                until("the next one was not started", || {
                    prefixes.starts().len() == held
                });
                std::thread::sleep(Duration::from_millis(5));
                assert_eq!(prefixes.starts().len(), held);
                let collected = prefixes.take(queue, start).expect("asked for");
                assert_eq!(hashes(&collected), walked[2 * round..2 * round + 2]);
                assert!(prefixes.starts().len() < held);
                start = collected.end(start);
            }
            // The queue is used up: one that was asked for ends empty.
            prefixes.ask(queue, start, chain_params(2));
            assert!(prefixes.take(queue, start).unwrap().candidates.is_empty());
        }
    }

    /// Many frames with mined holes, from the middle of a frame: split over
    /// threads, a collection is the plain one in every field, whatever ends
    /// it (count, gas, size, a transaction that isn't a plain transfer, the
    /// queue's end), chained or not.
    #[test]
    fn a_collection_split_over_threads_is_the_plain_one() {
        let store = FrameStore::new(1024);
        let queue = leak(FrameQueue::new(Duration::from_secs(600)));
        let mut mined = Vec::new();
        for frame in 0..700u64 {
            // Frames of one to seven, some mined in part and some whole.
            let txs: Vec<_> = (0..1 + frame % 7)
                .map(|i| tx(1 + (frame % 200) as u8, frame * 10 + i))
                .collect();
            let hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();
            let root = B256::from(U256::from(frame + 1));
            store.insert(
                root,
                hashes
                    .iter()
                    .map(|h| Bytes::copy_from_slice(&h[..]))
                    .collect(),
                hashes.clone(),
            );
            queue.push(&store, root, txs);
            for (i, hash) in hashes.into_iter().enumerate() {
                if frame % 11 == 3 || (frame + i as u64).is_multiple_of(5) {
                    mined.push(hash);
                }
            }
        }
        queue.mark_mined(&store, 1, &mined);
        let (_, all) = walk_from(queue, (0, 0), usize::MAX);
        assert!(all.len() > 1500, "{}", all.len());
        let base = crate::prefix_ahead::Params {
            gas_limit: u64::MAX,
            block_size_limit: None,
            withdrawals_rlp_length: 0,
            beneficiary: Address::ZERO,
            max_txs: 1000,
        };
        let shapes = [
            ("count", base),
            ("one", crate::prefix_ahead::Params { max_txs: 1, ..base }),
            (
                "gas",
                crate::prefix_ahead::Params {
                    gas_limit: 21_000 * 777,
                    ..base
                },
            ),
            (
                "size",
                crate::prefix_ahead::Params {
                    block_size_limit: Some(20_000),
                    ..base
                },
            ),
            (
                "not plain",
                crate::prefix_ahead::Params {
                    beneficiary: Address::repeat_byte(150),
                    ..base
                },
            ),
            (
                "all",
                crate::prefix_ahead::Params {
                    max_txs: 100_000,
                    ..base
                },
            ),
        ];
        let pool = crate::prefix_ahead::split_pool(4);
        for (what, params) in shapes {
            for start in [
                (0, 0),
                all[17].1,
                (all[17].1.0, all[17].1.1 + 1),
                all[900].1,
            ] {
                let collect = |pool, chained| {
                    let prefixes: &'static _ =
                        Box::leak(Box::new(crate::prefix_ahead::Prefixes::new(chained, pool)));
                    prefixes.ask(queue, start, params);
                    prefixes.take(queue, start).unwrap()
                };
                let plain = collect(None, false);
                for split in [collect(Some(pool), false), collect(Some(pool), true)] {
                    assert_eq!(hashes(&split), hashes(&plain), "{what} {start:?}");
                    assert_eq!(split.handed, plain.handed);
                    assert_eq!(split.keys, plain.keys);
                    assert_eq!(split.lengths, plain.lengths);
                    assert_eq!(split.reserved_gas, plain.reserved_gas);
                    assert_eq!(split.reserved_rlp, plain.reserved_rlp);
                    assert_eq!(
                        split.stopped.as_ref().map(|tx| *tx.hash()),
                        plain.stopped.as_ref().map(|tx| *tx.hash())
                    );
                    assert_eq!(split.end(start), plain.end(start));
                }
                let taken = plain.candidates.len();
                match what {
                    "count" if start != all[900].1 => assert_eq!(taken, 1000),
                    "one" => assert_eq!(taken, 1),
                    "gas" => assert!(taken <= 777 && (taken == 777 || start == all[900].1)),
                    "size" | "not plain" => {
                        assert!(
                            plain.stopped.is_some() && (1..1000).contains(&taken),
                            "{what} {start:?} {taken}"
                        )
                    }
                    "all" => assert!(plain.stopped.is_none() && taken < all.len() + 1),
                    _ => {}
                }
            }
        }
    }

    /// A walk that waits for the lock counts the wait and who held it; a
    /// queue whose holds are not timed counts nothing.
    #[test]
    fn a_walks_wait_for_the_lock_is_counted_for_its_holder() {
        const HOLD: Duration = Duration::from_millis(200);
        for (timed, holder) in [
            (true, Holder::Push),
            (true, Holder::Mark),
            (false, Holder::Mark),
        ] {
            let queue = FrameQueue::new(Duration::from_secs(60));
            let queue = leak(if timed { queue.timed() } else { queue });
            assert_eq!(queue.times_its_lock(), timed);
            let mut wait = LockWait::default();
            queue.walk((0, 0), &mut wait);
            assert_eq!(wait.push + wait.mark + wait.walk, Duration::ZERO);
            let (held, taken) = std::sync::mpsc::channel();
            let other = std::thread::spawn(move || {
                let inner = queue.lock_as(holder);
                held.send(()).unwrap();
                std::thread::sleep(HOLD);
                drop(inner);
            });
            taken.recv().unwrap();
            let mut wait = LockWait::default();
            queue.walk((0, 0), &mut wait);
            other.join().unwrap();
            if !timed {
                assert_eq!((wait.waited, wait.walks), (Duration::ZERO, 0));
                continue;
            }
            let (its, not) = match holder {
                Holder::Push => (wait.push, wait.mark),
                _ => (wait.mark, wait.push),
            };
            assert!(its >= HOLD, "{wait:?}");
            assert!(wait.waited > Duration::ZERO, "{wait:?}");
            assert_eq!((not, wait.walks), (Duration::ZERO, 1));
        }
    }

    /// A marking counts each of its holds once, the last one too.
    #[test]
    fn a_marking_and_a_push_count_their_holds() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)).timed());
        let txs = [tx(70, 0), tx(70, 1)];
        admit(&store, queue, 70, &txs);
        let times = || queue.lock_times.as_ref().unwrap().now();
        let [push, mark, _] = times();
        assert!(push > 0 && mark == 0);
        queue.mark_mined(&store, 1, &[*txs[0].hash()]);
        assert!(times()[Holder::Mark as usize] > 0);
        assert_eq!(times()[Holder::Push as usize], push);
        assert_eq!(queue.pending(), 1);
    }

    #[test]
    fn the_lock_switches_are_refused_on_profile1_and_outside_the_bench() {
        for switch in [
            LOCK_TIMES,
            n42_tx_types::frame_store::STORE_PARTS,
            crate::pool::NO_MAINTENANCE,
        ] {
            let refusal = |profile1: bool, on: &[&str]| {
                lock_refusal_from(profile1, |name| on.contains(&name).then(|| "1".to_owned()))
            };
            assert_eq!(refusal(false, &[switch, "N42_BENCH_UNSAFE"]), None);
            assert_eq!(refusal(true, &["N42_BENCH_UNSAFE"]), None);
            assert!(refusal(true, &[switch, "N42_BENCH_UNSAFE"]).is_some());
            assert!(refusal(false, &[switch]).is_some());
        }
    }

    /// One made early on a dry queue waits, takes what comes, and ends short
    /// once it is asked for.
    #[test]
    fn a_prefix_made_early_waits_for_transactions_until_it_is_asked_for() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        admit(&store, queue, 50, &[tx(50, 0), tx(50, 1), tx(50, 2)]);
        let prefixes = chain(true);
        prefixes.ask(queue, (0, 0), chain_params(2));
        until("no second one", || prefixes.starts().len() == 2);
        let first = prefixes.take(queue, (0, 0)).unwrap();
        let start = first.end((0, 0));
        // It holds one transaction and waits; three more come.
        std::thread::sleep(Duration::from_millis(20));
        let more = [tx(51, 0), tx(51, 1), tx(51, 2)];
        admit(&store, queue, 51, &more);
        std::thread::sleep(Duration::from_millis(20));
        prefixes.ask(queue, start, chain_params(2));
        let second = prefixes.take(queue, start).unwrap();
        assert_eq!(second.candidates.len(), 2);
        assert_eq!(hashes(&second)[1], *more[0].hash());
        // The third has two of its two; the fourth none, and is not waited for.
        let start = second.end(start);
        prefixes.ask(queue, start, chain_params(2));
        until("no fourth one", || prefixes.starts().len() == 2);
        let third = prefixes.take(queue, start).unwrap();
        assert_eq!(hashes(&third), [*more[1].hash(), *more[2].hash()]);
        let fourth = prefixes.take(queue, third.end(start)).unwrap();
        assert!(fourth.candidates.is_empty());
    }

    /// Another block wins and takes a transaction out of the prefix made
    /// early: it is refused at the take and the build walks by itself. The
    /// same when a transaction comes back in front of those collected.
    #[test]
    fn a_prefix_the_queue_no_longer_holds_is_refused_at_the_take() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let frames: Vec<[_; 3]> = (60..64u8)
            .map(|frame| [tx(frame, 0), tx(frame, 1), tx(frame, 2)])
            .collect();
        for (frame, txs) in (60..64u8).zip(&frames) {
            admit(&store, queue, frame, txs);
        }
        let prefixes = chain(true);
        prefixes.ask(queue, (0, 0), chain_params(3));
        until("no second one", || prefixes.starts().len() == 2);
        let start = prefixes.starts()[1];
        std::thread::sleep(Duration::from_millis(20));
        let other: Vec<B256> = frames[0]
            .iter()
            .chain([&frames[1][1]])
            .map(|tx| *tx.hash())
            .collect();
        queue.mark_mined(&store, 5, &other);
        prefixes.ask(queue, start, chain_params(3));
        assert!(prefixes.take(queue, start).is_none());
        assert!(
            prefixes.starts().is_empty(),
            "what came after it is dropped too"
        );
        // Asked again, it is what the queue holds now.
        prefixes.ask(queue, start, chain_params(3));
        let again = prefixes.take(queue, start).unwrap();
        assert_eq!(
            hashes(&again),
            [
                *frames[1][0].hash(),
                *frames[1][2].hash(),
                *frames[2][0].hash()
            ]
        );

        // That block is replaced: its transaction is back in the middle.
        prefixes.ask(queue, start, chain_params(3));
        std::thread::sleep(Duration::from_millis(20));
        let replaced: Vec<B256> = frames[0].iter().map(|tx| *tx.hash()).collect();
        queue.mark_mined(&store, 5, &replaced);
        assert!(prefixes.take(queue, start).is_none());
    }

    /// A build that ends elsewhere, or with other parameters, never gets a
    /// prefix made early for another one.
    #[test]
    fn a_build_that_ends_elsewhere_replaces_the_whole_chain() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        for frame in 70..74u8 {
            admit(
                &store,
                queue,
                frame,
                &[tx(frame, 0), tx(frame, 1), tx(frame, 2)],
            );
        }
        let (walked, handed) = walk_from(queue, (0, 0), 12);
        let prefixes = chain(true);
        prefixes.ask(queue, (0, 0), chain_params(2));
        until("no second one", || prefixes.starts().len() == 2);
        // Another parent took one transaction only.
        let start = handed[1].1;
        prefixes.ask(queue, start, chain_params(2));
        assert_eq!(prefixes.starts()[0], start);
        assert!(prefixes.take(queue, (0, 0)).is_none());
        until("no follower", || prefixes.starts().len() == 2);
        assert_eq!(hashes(&prefixes.take(queue, start).unwrap()), walked[1..3]);
        // The next one was made for blocks of two; a build of three asks.
        let next = prefixes.starts()[0];
        prefixes.ask(queue, next, chain_params(3));
        assert_eq!(hashes(&prefixes.take(queue, next).unwrap()), walked[3..6]);
    }

    #[test]
    fn a_child_build_walks_on_from_its_parents_frontier() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let first = [tx(1, 0), tx(1, 1), tx(1, 2)];
        let second = [tx(2, 0), tx(2, 1)];
        admit(&store, queue, 1, &first);
        admit(&store, queue, 2, &second);

        // The parent takes the first four transactions it is handed (mid-frame).
        let (parent, handed) = walk_from(queue, (0, 0), 4);
        assert_eq!(handed.len(), 4);
        let frontier = frontier_of(&handed, &parent).expect("the block is the walk's prefix");
        assert_eq!(frontier, (1, 1));
        // Not the prefix (a transaction left out, or another order): no frontier.
        assert_eq!(frontier_of(&handed, &[parent[0], parent[2]]), None);
        assert_eq!(frontier_of(&handed, &[]), None);

        let root = B256::repeat_byte(9);
        // Before the parent is applied a child waits for its frontier, not for it.
        assert_eq!(queue.wait_parent(7, root, Duration::ZERO), (false, None));
        queue.set_frontier(7, root, frontier);
        assert_eq!(
            queue.wait_parent(7, root, Duration::ZERO),
            (false, Some(frontier))
        );
        // Another parent at that height has no frontier.
        assert_eq!(
            queue.wait_parent(7, B256::repeat_byte(8), Duration::ZERO),
            (false, None)
        );

        // The child, from the frontier, is handed only what the parent left.
        let (child, _) = walk_from(queue, frontier, usize::MAX);
        assert_eq!(child, vec![*second[1].hash()]);

        // Once the parent is applied its frontier still holds (what lies
        // before it is mined); a parent without one starts from the front.
        queue.mark_mined(&store, 7, &parent);
        assert_eq!(
            queue.wait_parent(7, root, Duration::ZERO),
            (false, Some(frontier))
        );
        assert_eq!(
            queue.wait_parent(7, B256::repeat_byte(8), Duration::ZERO),
            (true, None)
        );
        assert_eq!(drain(queue), vec![*second[1].hash()]);
    }

    #[test]
    fn a_block_larger_than_a_mark_chunk_is_marked_and_reverted_whole() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let frames: Vec<Vec<QueuedTx>> = (0..3u8)
            .map(|seed| {
                (0..(MARK_CHUNK as u64))
                    .map(|nonce| tx(seed + 10, nonce))
                    .collect()
            })
            .collect();
        for (seed, frame) in frames.iter().enumerate() {
            admit(&store, queue, seed as u8 + 10, frame);
        }
        let all: Vec<B256> = frames.iter().flatten().map(|tx| *tx.hash()).collect();
        // Two whole frames and part of the third: more than two chunks.
        let block = &all[..2 * MARK_CHUNK + 7];
        queue.mark_mined(&store, 3, block);
        assert!(queue.wait_applied(3, Duration::ZERO));
        assert_eq!(queue.pending(), all.len() - block.len());
        assert_eq!(drain(queue), all[block.len()..].to_vec());
        queue.revert_mined(3);
        assert_eq!(queue.pending(), all.len());
        assert_eq!(drain(queue), all);
    }

    #[test]
    fn a_block_marked_by_its_walked_places_matches_one_marked_by_hash() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let first = [tx(21, 0), tx(21, 1), tx(21, 2)];
        let second = [tx(22, 0), tx(22, 1)];
        admit(&store, queue, 21, &first);
        admit(&store, queue, 22, &second);
        let (block, handed) = walk_from(queue, (0, 0), 4);
        // A place whose transaction is not the one named is left alone.
        let mut walked = handed[..4].to_vec();
        walked[1].0 = B256::repeat_byte(0xEE);
        queue.mark_walked(6, &walked);
        assert!(queue.wait_applied(6, Duration::ZERO));
        assert_eq!(queue.pending(), 2);
        assert_eq!(drain(queue), vec![block[1], *second[1].hash()]);
        // Its canonical notification (same block) changes nothing more.
        queue.mark_mined(
            &store,
            6,
            &walked.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        );
        assert_eq!(queue.pending(), 2);
        // A reorg gives back what it took, in place.
        queue.revert_mined(6);
        assert_eq!(queue.pending(), 5);
        assert_eq!(
            drain(queue),
            block
                .iter()
                .copied()
                .chain([*second[1].hash()])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_frame_that_arrives_after_its_block_is_not_queued() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let late = [tx(3, 0), tx(3, 1)];
        queue.mark_mined(&store, 1, &[*late[0].hash()]);
        admit(&store, queue, 3, &late);
        assert_eq!(drain(queue), vec![*late[1].hash()]);
    }

    #[test]
    fn a_transaction_filed_under_an_earlier_frame_is_queued_once() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let shared = tx(4, 0);
        admit(&store, queue, 4, std::slice::from_ref(&shared));
        admit(&store, queue, 5, &[shared.clone(), tx(4, 1)]);
        assert_eq!(queue.pending(), 2);
        assert_eq!(drain(queue).len(), 2);
    }

    /// `admit` with the places the store insert returns, pushed without a
    /// lookup under the queue lock.
    fn admit_located(store: &FrameStore, queue: &FrameQueue, seed: u8, txs: &[QueuedTx]) {
        let root = B256::repeat_byte(seed);
        let hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();
        let bytes = hashes
            .iter()
            .map(|h| Bytes::copy_from_slice(&h[..]))
            .collect();
        let located = store
            .insert_located(root, bytes, hashes.clone(), Vec::new())
            .expect("a new frame is kept");
        assert_eq!(located.places, store.locate_all(&hashes));
        queue.push_located(store, root, txs.to_vec(), located);
    }

    #[test]
    fn a_push_with_the_places_from_the_insert_queues_what_a_push_does() {
        let run = |located: bool| {
            let store = FrameStore::new(16);
            let queue = leak(FrameQueue::new(Duration::from_secs(60)));
            let shared = tx(8, 0);
            let late = tx(9, 0);
            queue.mark_mined(&store, 1, &[*late.hash()]);
            let frames: [(u8, Vec<QueuedTx>); 3] = [
                (8, vec![shared.clone()]),
                (9, vec![shared.clone(), tx(8, 1)]),
                (10, vec![late.clone(), tx(9, 1)]),
            ];
            for (seed, txs) in &frames {
                if located {
                    admit_located(&store, queue, *seed, txs);
                } else {
                    admit(&store, queue, *seed, txs);
                }
            }
            (queue.pending(), drain(queue))
        };
        let (pending, order) = run(true);
        assert_eq!((pending, order.clone()), run(false));
        assert_eq!(pending, 3);
        assert_eq!(order.len(), 3);
    }

    /// A frame that leaves the store between its insert and its push is not
    /// queued; one that left and came back is.
    #[test]
    fn a_located_push_of_a_frame_that_left_the_store_ends_as_a_plain_one() {
        for back in [false, true] {
            let run = |with_places: bool| {
                let store = FrameStore::new(2);
                let queue = leak(FrameQueue::new(Duration::from_secs(60)));
                let insert = |seed: u8| {
                    let hash = *tx(seed, 0).hash();
                    let bytes = vec![Bytes::copy_from_slice(&hash[..])];
                    store.insert_located(B256::repeat_byte(seed), bytes, vec![hash], Vec::new())
                };
                let first = insert(20).unwrap();
                assert!(store.still_filed(&first));
                insert(21).unwrap();
                assert!(store.still_filed(&first));
                insert(22).unwrap();
                assert!(!store.still_filed(&first));
                if back {
                    assert!(store.still_filed(&insert(20).unwrap()));
                    assert!(!store.still_filed(&first));
                }
                let (root, txs) = (B256::repeat_byte(20), vec![tx(20, 0)]);
                if with_places {
                    queue.push_located(&store, root, txs, first)
                } else {
                    queue.push(&store, root, txs)
                }
            };
            assert_eq!(run(true), usize::from(back));
            assert_eq!(run(false), usize::from(back));
        }
    }

    /// Random frames that share transactions, come twice, leave a small store
    /// before their push and are mined or given back in between: every push
    /// queues as many, and the queue hands out the same in the same order,
    /// with the places of the insert as with a lookup under the lock.
    #[test]
    fn located_pushes_decide_as_plain_ones_on_random_frames() {
        use rand::{Rng, RngExt, SeedableRng};
        fn below(rng: &mut impl Rng, end: usize) -> usize {
            rng.random_range(0..end)
        }
        let mut left_before_push = 0;
        for seed in 0..200u64 {
            let mut run = |with_places: bool| {
                let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
                let store = FrameStore::new(3);
                let queue = leak(FrameQueue::new(Duration::from_secs(600)));
                let mut nonces = [0u64; 4];
                let mut frames: Vec<Vec<QueuedTx>> = Vec::new();
                let mut waiting = Vec::new();
                let mut trace = Vec::new();
                let mut height = 0;
                for _ in 0..120 {
                    match below(&mut rng, 10) {
                        0..=3 => {
                            let again = !frames.is_empty() && below(&mut rng, 5) == 0;
                            let txs = if again {
                                frames[below(&mut rng, frames.len())].clone()
                            } else {
                                let mut txs = Vec::new();
                                for _ in 0..1 + below(&mut rng, 4) {
                                    let sender = below(&mut rng, 4);
                                    // Now and then one that an earlier frame has.
                                    let older = below(&mut rng, 4) == 0 && nonces[sender] > 0;
                                    let nonce = nonces[sender] - u64::from(older);
                                    nonces[sender] += u64::from(!older);
                                    let one = tx(1 + sender as u8, nonce);
                                    if txs.iter().all(|tx: &QueuedTx| tx.hash() != one.hash()) {
                                        txs.push(one);
                                    }
                                }
                                frames.push(txs.clone());
                                txs
                            };
                            let hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();
                            let root = n42_tx_types::frame_root(&hashes);
                            let bytes = hashes
                                .iter()
                                .map(|h| Bytes::copy_from_slice(&h[..]))
                                .collect();
                            if let Some(at) = store.insert_located(root, bytes, hashes, Vec::new())
                            {
                                waiting.push((root, txs, at));
                            }
                        }
                        4..=7 if !waiting.is_empty() => {
                            let one = below(&mut rng, waiting.len());
                            let (root, txs, at) = waiting.remove(one);
                            left_before_push += usize::from(!store.still_filed(&at));
                            trace.push(if with_places {
                                queue.push_located(&store, root, txs, at)
                            } else {
                                queue.push(&store, root, txs)
                            });
                        }
                        8 if !frames.is_empty() => {
                            height += 1;
                            let block = &frames[below(&mut rng, frames.len())];
                            let mined: Vec<B256> = block.iter().map(|tx| *tx.hash()).collect();
                            queue.mark_mined(&store, height, &mined);
                        }
                        9 if height > 0 => {
                            queue.revert_mined(height);
                            height -= 1;
                        }
                        _ => {}
                    }
                    trace.push(queue.pending());
                }
                (trace, walk_from(queue, (0, 0), usize::MAX).1)
            };
            let ((plain, handed), (located, same)) = (run(false), run(true));
            assert_eq!(plain, located, "seed {seed}");
            assert!(
                !handed.is_empty() || plain.last() == Some(&0),
                "seed {seed}"
            );
            assert_eq!(handed, same, "seed {seed}");
        }
        assert!(left_before_push > 400, "{left_before_push}");
    }

    #[test]
    fn frames_past_their_time_to_live_are_dropped_on_the_next_push() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::ZERO));
        admit(&store, queue, 6, &[tx(6, 0)]);
        let kept = [tx(7, 0)];
        admit(&store, queue, 7, &kept);
        assert_eq!(queue.pending(), 1);
        assert_eq!(drain(queue), vec![*kept[0].hash()]);
    }

    #[test]
    fn a_builder_waits_for_its_parent_only_while_transactions_are_queued() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        // Nothing queued: no reason to wait.
        assert!(queue.wait_applied(9, Duration::from_millis(1)));
        admit(&store, queue, 8, &[tx(8, 0)]);
        assert!(!queue.wait_applied(9, Duration::from_millis(1)));
        queue.mark_mined(&store, 9, &[]);
        assert!(queue.wait_applied(9, Duration::from_millis(1)));
    }

    #[test]
    fn a_sender_marked_invalid_is_skipped_for_the_rest_of_the_build() {
        let store = FrameStore::new(16);
        let queue = leak(FrameQueue::new(Duration::from_secs(60)));
        let txs = [tx(9, 0), tx(9, 1), tx(10, 0)];
        admit(&store, queue, 9, &txs);
        let mut best = QueuedFrameTransactions::new(queue, || {
            reth_transaction_pool::noop::NoopTransactionPool::<N42PooledTransaction>::new()
                .best_transactions()
        });
        let first = best.next().unwrap();
        best.mark_invalid(
            &first,
            InvalidPoolTransactionError::Consensus(
                reth_primitives_traits::transaction::error::InvalidTransactionError::TxTypeNotSupported,
            ),
        );
        assert_eq!(best.next().map(|tx| *tx.hash()), Some(*txs[2].hash()));
        assert!(best.next().is_none());
    }
}
