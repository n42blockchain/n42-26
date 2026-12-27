//! Perf branch (`N42_PREFIX_AHEAD=1` with `N42_FRAME_FRONTIER=1`, off by
//! default): the next block's parallel-prefix candidates are taken from the
//! frame queue while this block is still executing.
//!
//! Taking a full block's candidates (~190k) is ~23 ms of one thread, nearly
//! all of it touching each transaction once. A block this node builds that
//! takes a full prefix ends its walk at a known place; the block built on it
//! (when its parent took exactly that prefix) walks on from there. So once a
//! full prefix is collected, a helper thread collects the next one from that
//! place, with the same checks, and the child's build takes the result
//! instead of walking those transactions itself.
//!
//! The result is keyed by the place it starts at and by the parameters its
//! checks used. A child whose walk starts elsewhere never sees it; one whose
//! parameters differ gets its transactions back in walk order, as if it had
//! walked them.
//!
//! `N42_PREFIX_AHEAD_CHAIN=1` (off by default): a full prefix that ends at a
//! known place starts the collection of the one after it at once, so the
//! block after next is collected while the next one still waits for its
//! build. At most two are held, those being collected included. One made
//! early waits for transactions when the queue runs dry, until its build asks
//! for it, and is compared with the queue when it is taken.
//!
//! `N42_PREFIX_AHEAD_THREADS=<n>` (off by default): the walk's handles and the
//! transactions' checks are made by `n` threads, frame by frame. What is
//! kept, and where the prefix ends, is still decided in the queue's order.

use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU8, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};

use crate::frame_queue::{FrameQueue, QueuePosition, QueuedTx};

/// What a prefix candidate's checks depend on besides the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    pub gas_limit: u64,
    pub block_size_limit: Option<usize>,
    pub withdrawals_rlp_length: usize,
    pub beneficiary: Address,
    pub max_txs: usize,
}

/// A prefix collected ahead of its build.
pub(crate) struct Collected {
    pub params: Params,
    /// Candidates in walk order.
    pub candidates: Vec<QueuedTx>,
    /// (sender, recipient) per candidate.
    pub keys: Vec<(Address, Address)>,
    /// Encoded length per candidate (0 without a size limit).
    pub lengths: Vec<usize>,
    pub reserved_gas: u64,
    pub reserved_rlp: usize,
    /// The transaction that ended the prefix (not a plain transfer, or not
    /// fitting); it goes first to the ordinary loop.
    pub stopped: Option<QueuedTx>,
    /// Everything the walk handed out, with places, for the walk record.
    pub handed: Vec<(B256, QueuePosition)>,
    /// `N42_PARTITION_AHEAD=1`: the candidates' sender partition, made here
    /// off the build's path.
    pub groups: Option<Vec<Vec<usize>>>,
    /// `N42_CONVERT_AHEAD=1`: each candidate as the block carries it, in
    /// the run's slots, made here off the build's path.
    pub converted: Option<Vec<std::sync::OnceLock<alloy_consensus::transaction::Recovered<n42_tx_types::N42TxEnvelope>>>>,
    pub steps: Steps,
}

impl Collected {
    /// The place after the last transaction handed out.
    pub(crate) fn end(&self, start: QueuePosition) -> QueuePosition {
        self.handed
            .last()
            .map_or(start, |(_, (sequence, position))| (*sequence, position + 1))
    }

    /// Every transaction the walk handed out, in order.
    pub(crate) fn into_handed_transactions(self) -> Vec<QueuedTx> {
        let mut all = self.candidates;
        all.extend(self.stopped);
        all
    }
}

/// What a collection reads of a transaction.
struct Facts {
    hash: B256,
    sender: Address,
    gas: u64,
    checked: Option<(Address, bool, usize)>,
}

impl Facts {
    fn of(tx: &QueuedTx, beneficiary: Address, sized: bool) -> Self {
        Self {
            hash: *tx.hash(),
            sender: tx.sender(),
            gas: tx.gas_limit(),
            checked: check(tx, beneficiary, sized),
        }
    }
}

impl Collected {
    /// Takes the next transaction of the walk; whether the prefix ends here.
    fn add(&mut self, at: QueuePosition, tx: QueuedTx, facts: Facts) -> bool {
        self.handed.push((facts.hash, at));
        let taken = facts.checked.filter(|(_, plain, length)| {
            *plain
                && fits(
                    &self.params,
                    self.reserved_gas,
                    self.reserved_rlp,
                    facts.gas,
                    *length,
                )
        });
        let Some((to, _, length)) = taken else {
            self.stopped = Some(tx);
            return true;
        };
        self.reserved_gas += facts.gas;
        self.reserved_rlp += length;
        self.keys.push((facts.sender, to));
        self.lengths.push(length);
        self.candidates.push(tx);
        self.candidates.len() >= self.params.max_txs
    }
}

/// The prefix checks of one candidate: its recipient, whether it is a plain
/// transfer, its encoded length. `None` for a contract creation.
pub(crate) fn check<T>(
    pool_tx: &ValidPoolTransaction<T>,
    beneficiary: Address,
    sized: bool,
) -> Option<(Address, bool, usize)>
where
    T: PoolTransaction<Consensus = n42_tx_types::N42TxEnvelope>,
{
    let to = pool_tx.to()?;
    // 0x50 executes as an EIP-1559 call from its key's address
    // (`n42_tx_types::execution`), so a plain 0x50 transfer is one too.
    let plain = (pool_tx.tx_type() <= 2 || pool_tx.tx_type() == n42_tx_types::ALT_SIG_TX_TYPE_ID)
        && pool_tx.transaction.input().is_empty()
        && pool_tx
            .transaction
            .access_list()
            .is_none_or(|list| list.is_empty())
        && pool_tx.sender() != to
        && pool_tx.sender() != beneficiary
        && to != beneficiary;
    let length = if sized {
        alloy_rlp::Encodable::length(pool_tx.transaction.consensus_ref().inner())
    } else {
        0
    };
    Some((to, plain, length))
}

/// Whether a candidate with `gas` and `length` fits after what is reserved.
pub(crate) fn fits(
    params: &Params,
    reserved_gas: u64,
    reserved_rlp: usize,
    gas: u64,
    length: usize,
) -> bool {
    gas <= params.gas_limit.saturating_sub(reserved_gas)
        && reserved_rlp
            .saturating_add(length)
            .saturating_add(params.withdrawals_rlp_length)
            .saturating_add(1024)
            <= params.block_size_limit.unwrap_or(usize::MAX)
}

pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PREFIX_AHEAD").is_ok_and(|v| v == "1"))
}

/// Whether a full prefix starts the collection of the one after it
/// (`N42_PREFIX_AHEAD_CHAIN=1`).
fn chain_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PREFIX_AHEAD_CHAIN").is_ok_and(|v| v == "1"))
}

/// Why this node must not start with `N42_PREFIX_AHEAD_CHAIN=1`, or `None`
/// when it may (or the switch is off): a bench-only switch, never on a
/// Profile-1 genesis, and meaningful only with runs made ahead.
pub fn chain_refusal(profile1_node: bool) -> Option<String> {
    chain_refusal_from(profile1_node, |name| std::env::var(name).ok())
}

fn chain_refusal_from(profile1_node: bool, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let on = |name: &str| var(name).as_deref() == Some("1");
    if !on("N42_PREFIX_AHEAD_CHAIN") {
        return None;
    }
    let refuse = |why: &str| Some(format!("N42_PREFIX_AHEAD_CHAIN refused: {why}"));
    if !on("N42_BENCH_UNSAFE") {
        return refuse("a bench-only switch; set N42_BENCH_UNSAFE=1");
    }
    if profile1_node {
        return refuse("the genesis is Profile 1");
    }
    if !on("N42_PREFIX_AHEAD") || !on("N42_EXECUTE_AHEAD") {
        return refuse("needs N42_PREFIX_AHEAD=1 and N42_EXECUTE_AHEAD=1");
    }
    None
}

const THREADS: &str = "N42_PREFIX_AHEAD_THREADS";

/// Largest pool the switch gives.
const MAX_THREADS: usize = 32;

/// The thread count a value of [`THREADS`] asks for: `None` when it is unset,
/// an error when it is not a count of 1 to [`MAX_THREADS`].
fn threads_of(value: Option<&str>) -> Result<Option<usize>, String> {
    let Some(value) = value else { return Ok(None) };
    match value.parse::<usize>() {
        Ok(threads) if (1..=MAX_THREADS).contains(&threads) => Ok(Some(threads)),
        _ => Err(format!(
            "{THREADS}={value} is not a count of 1 to {MAX_THREADS}"
        )),
    }
}

/// Why this node must not start with `N42_PREFIX_AHEAD_THREADS` as it is, or
/// `None` when it may (or the switch is unset): a bench-only switch, never on
/// a Profile-1 genesis.
pub fn threads_refusal(profile1_node: bool) -> Option<String> {
    threads_refusal_from(profile1_node, |name| std::env::var(name).ok())
}

fn threads_refusal_from(
    profile1_node: bool,
    var: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    match threads_of(var(THREADS).as_deref()) {
        Ok(None) => return None,
        Ok(Some(_)) => {}
        Err(error) => return Some(error),
    }
    let on = |name: &str| var(name).as_deref() == Some("1");
    let refuse = |why: &str| Some(format!("{THREADS} refused: {why}"));
    if !on("N42_BENCH_UNSAFE") {
        return refuse("a bench-only switch; set N42_BENCH_UNSAFE=1");
    }
    if profile1_node {
        return refuse("the genesis is Profile 1");
    }
    if !on("N42_PREFIX_AHEAD") {
        return refuse("needs N42_PREFIX_AHEAD=1");
    }
    None
}

/// A pool for the collections. Nothing else may run on it: a walk waits for
/// it while it holds the queue's lock.
pub(crate) fn split_pool(threads: usize) -> &'static rayon::ThreadPool {
    Box::leak(Box::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("n42-prefix-{i}"))
            .build()
            .expect("a thread pool for the collections"),
    ))
}

/// Most prefixes held at once, those still being collected included.
const MAX_HELD: usize = 2;

/// How long a prefix collected early sleeps before it looks at a dry queue
/// again.
const DRY_WAIT: Duration = Duration::from_millis(1);

/// Collected before any build asked: a dry queue is waited for.
const EARLY: u8 = 0;
/// A build asked for it: it ends with what the queue holds.
const WANTED: u8 = 1;
/// Nobody will take it.
const DROPPED: u8 = 2;

/// What a collection and its holder tell each other.
#[derive(Default)]
struct Link {
    state: AtomicU8,
    /// Where a full prefix ended. Set and read under the holder's lock.
    end: OnceLock<QueuePosition>,
}

struct Held {
    start: QueuePosition,
    params: Params,
    link: Arc<Link>,
    job: JoinHandle<Collected>,
}

/// The prefixes collected ahead, in the order of the queue.
pub(crate) struct Prefixes {
    chained: bool,
    /// The threads a collection is split over, if it is.
    pool: Option<&'static rayon::ThreadPool>,
    held: Mutex<VecDeque<Held>>,
}

impl Prefixes {
    pub(crate) const fn new(chained: bool, pool: Option<&'static rayon::ThreadPool>) -> Self {
        Self {
            chained,
            pool,
            held: Mutex::new(VecDeque::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drop_all(held: &mut VecDeque<Held>) {
        for one in held.drain(..) {
            one.link.state.store(DROPPED, Ordering::Release);
        }
    }

    /// A build ended at `start` and asks for the prefix from there: the one
    /// being collected early, or a new one in place of all that are held.
    pub(crate) fn ask(
        &'static self,
        queue: &'static FrameQueue,
        start: QueuePosition,
        params: Params,
    ) {
        let mut held = self.lock();
        if self.chained
            && let Some(at) = held
                .iter()
                .position(|one| one.start == start && one.params == params)
        {
            for passed in held.drain(..at) {
                passed.link.state.store(DROPPED, Ordering::Release);
            }
            let link = Arc::clone(&held[0].link);
            link.state.store(WANTED, Ordering::Release);
            if let Some(end) = link.end.get() {
                self.follow(&mut held, queue, *end, params);
            }
            return;
        }
        Self::drop_all(&mut held);
        self.start(&mut held, queue, start, params, WANTED);
    }

    /// Starts the prefix after one that was asked for and ended at `end`.
    fn follow(
        &'static self,
        held: &mut VecDeque<Held>,
        queue: &'static FrameQueue,
        end: QueuePosition,
        params: Params,
    ) {
        if self.chained && held.len() < MAX_HELD && held.iter().all(|one| one.start != end) {
            self.start(held, queue, end, params, EARLY);
        }
    }

    fn start(
        &'static self,
        held: &mut VecDeque<Held>,
        queue: &'static FrameQueue,
        start: QueuePosition,
        params: Params,
        state: u8,
    ) {
        let link = Arc::new(Link {
            state: AtomicU8::new(state),
            end: OnceLock::new(),
        });
        let own = Arc::clone(&link);
        let job = std::thread::Builder::new()
            .name("prefix-ahead".into())
            .spawn(move || {
                let mut collected = collect(queue, start, params, &own.state, self.pool);
                self.ended(queue, &collected, start, &own);
                finish(&mut collected, &own.state, queue.times_its_lock());
                collected
            });
        match job {
            Ok(job) => held.push_back(Held {
                start,
                params,
                link,
                job,
            }),
            Err(error) => {
                tracing::debug!(target: "n42::payload", %error, "prefix-ahead thread not started");
            }
        }
    }

    /// The walk of a prefix is over: the next one may start at its end.
    fn ended(
        &'static self,
        queue: &'static FrameQueue,
        collected: &Collected,
        start: QueuePosition,
        link: &Link,
    ) {
        if !self.chained
            || collected.stopped.is_some()
            || collected.candidates.len() < collected.params.max_txs
        {
            return;
        }
        let mut held = self.lock();
        let end = collected.end(start);
        let _ = link.end.set(end);
        if link.state.load(Ordering::Acquire) == WANTED {
            self.follow(&mut held, queue, end, collected.params);
        }
    }

    /// The prefix collected from `start`, if one was started there and still
    /// is what the queue holds.
    pub(crate) fn take(&self, queue: &FrameQueue, start: QueuePosition) -> Option<Collected> {
        let one = {
            let mut held = self.lock();
            let at = held.iter().position(|one| one.start == start)?;
            let one = held.remove(at)?;
            // It must not go on waiting for transactions.
            one.link.state.store(WANTED, Ordering::Release);
            one
        };
        let waited = Instant::now();
        let collected = one.job.join().ok()?;
        metrics::histogram!("n42_prefix_ahead_join_ms")
            .record(waited.elapsed().as_secs_f64() * 1000.0);
        if self.chained && !queue.holds_exactly(start, collected.end(start), &collected.handed) {
            // Another block took some of it, or gave some back.
            Self::drop_all(&mut self.lock());
            metrics::counter!("n42_prefix_ahead_stale_total").increment(1);
            tracing::info!(target: "n42::payload", "N42_PREFIX_AHEAD: the queue changed under a prefix, dropped");
            return None;
        }
        Some(collected)
    }

    #[cfg(test)]
    pub(crate) fn starts(&self) -> Vec<QueuePosition> {
        self.lock().iter().map(|one| one.start).collect()
    }
}

/// The node's prefixes.
fn prefixes() -> &'static Prefixes {
    static PREFIXES: OnceLock<Prefixes> = OnceLock::new();
    PREFIXES.get_or_init(|| {
        let threads = threads_of(std::env::var(THREADS).ok().as_deref());
        Prefixes::new(chain_enabled(), threads.ok().flatten().map(split_pool))
    })
}

/// Asks for the prefix that starts at `start`, in place of any other.
pub(crate) fn spawn(queue: &'static FrameQueue, start: QueuePosition, params: Params) {
    prefixes().ask(queue, start, params);
}

/// The prefix collected from `start`, if one was started there.
pub(crate) fn take(queue: &FrameQueue, start: QueuePosition) -> Option<Collected> {
    prefixes().take(queue, start)
}

/// Walks the queue from `start` until the prefix is full or ends. A dry queue
/// ends it too, unless it is collected early.
fn collect(
    queue: &'static FrameQueue,
    start: QueuePosition,
    params: Params,
    state: &AtomicU8,
    pool: Option<&rayon::ThreadPool>,
) -> Collected {
    let mut collected = Collected {
        params,
        candidates: Vec::with_capacity(params.max_txs),
        keys: Vec::with_capacity(params.max_txs),
        lengths: Vec::with_capacity(params.max_txs),
        reserved_gas: 0,
        reserved_rlp: 0,
        stopped: None,
        handed: Vec::with_capacity(params.max_txs),
        groups: None,
        converted: None,
        steps: Steps::default(),
    };
    let mut steps = Steps {
        early: state.load(Ordering::Acquire) == EARLY,
        ..Default::default()
    };
    let sized = params.block_size_limit.is_some();
    let mut cursor = start;
    let wait = &mut steps.lock;
    while collected.candidates.len() < params.max_txs {
        let asked = Instant::now();
        let (frames, next) = match pool {
            None => {
                let (transactions, next) = queue.walk(cursor, &mut *wait);
                (vec![transactions], next)
            }
            Some(pool) => {
                let wanted = params.max_txs - collected.candidates.len();
                queue.walk_split(cursor, wanted, pool, &mut *wait)
            }
        };
        steps.walk += asked.elapsed();
        if next == cursor {
            if state.load(Ordering::Acquire) != EARLY {
                break;
            }
            std::thread::sleep(DRY_WAIT);
            steps.dry += asked.elapsed();
            continue;
        }
        if state.load(Ordering::Acquire) == DROPPED {
            break;
        }
        cursor = next;
        let checking = Instant::now();
        let ended = match pool {
            None => frames.into_iter().flatten().any(|(at, tx)| {
                let facts = Facts::of(&tx, params.beneficiary, sized);
                collected.add(at, tx, facts)
            }),
            Some(pool) => {
                use rayon::prelude::*;
                let facts: Vec<Vec<Facts>> = pool.install(|| {
                    frames
                        .par_iter()
                        .map(|frame| {
                            let facts =
                                |(_, tx): &(_, QueuedTx)| Facts::of(tx, params.beneficiary, sized);
                            frame.iter().map(facts).collect()
                        })
                        .collect()
                });
                frames
                    .into_iter()
                    .flatten()
                    .zip(facts.into_iter().flatten())
                    .any(|((at, tx), facts)| collected.add(at, tx, facts))
            }
        };
        steps.check += checking.elapsed();
        if ended {
            break;
        }
    }
    collected.steps = steps;
    collected
}

/// How long the steps of a collection took.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Steps {
    early: bool,
    /// The queue's lock and the handles copied under it.
    walk: Duration,
    /// Each transaction's fields read, checked and noted.
    check: Duration,
    /// Waiting for transactions, not in the others.
    dry: Duration,
    /// Of `walk`, the wait for the queue's lock, when that is timed.
    lock: crate::frame_queue::LockWait,
}

/// Makes what a run needs besides the candidates.
fn finish(collected: &mut Collected, state: &AtomicU8, timed_lock: bool) {
    if state.load(Ordering::Acquire) == DROPPED {
        return;
    }
    let started = Instant::now();
    if partition_ahead_enabled() {
        collected.groups = n42_execution::parallel_common::partition_by_sender(
            &collected.keys,
            collected.params.beneficiary,
        )
        .ok();
    }
    let partition = started.elapsed();
    if convert_ahead_enabled() {
        use rayon::prelude::*;
        collected.converted = Some(
            collected
                .candidates
                .par_iter()
                .with_min_len(2048)
                .map(|tx| std::sync::OnceLock::from(tx.to_consensus()))
                .collect(),
        );
    }
    let convert = started.elapsed() - partition;
    let steps = collected.steps;
    let ms = |time: Duration| time.as_secs_f64() * 1000.0;
    let total = steps.walk + steps.check + partition + convert;
    metrics::histogram!("n42_prefix_ahead_collect_ms").record(ms(total));
    if collected.candidates.len() >= 10_000 {
        tracing::info!(
            target: "n42::payload",
            candidates = collected.candidates.len(),
            groups = collected.groups.as_ref().map_or(0, Vec::len),
            early = steps.early,
            total_ms = ms(total),
            walk_ms = ms(steps.walk),
            check_ms = ms(steps.check),
            partition_ms = ms(partition),
            convert_ms = ms(convert),
            dry_ms = ms(steps.dry),
            "N42_PREFIX_AHEAD: prefix collected"
        );
        if timed_lock {
            let lock = steps.lock;
            tracing::info!(
                target: "n42::payload",
                early = steps.early,
                walk_ms = ms(steps.walk),
                wait_ms = ms(lock.waited),
                push_ms = ms(lock.push),
                mark_ms = ms(lock.mark),
                other_walk_ms = ms(lock.walk),
                walks = lock.walks,
                "N42_QUEUE_LOCK_TIMES: waits of a collection"
            );
        }
    }
}

/// Whether a prefix collected ahead also converts its candidates to the
/// form the block carries (`N42_CONVERT_AHEAD=1`, off by default): the
/// run's conversion then finds them made.
pub(crate) fn convert_ahead_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_CONVERT_AHEAD").is_ok_and(|v| v == "1"))
}

/// Whether a prefix collected ahead is also partitioned by sender ahead
/// (`N42_PARTITION_AHEAD=1`, off by default).
pub(crate) fn partition_ahead_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PARTITION_AHEAD").is_ok_and(|v| v == "1"))
}

thread_local! {
    /// The collected prefix the current build on this thread starts from.
    static CURRENT: RefCell<Option<Collected>> = const { RefCell::new(None) };
    /// The place after the last transaction a frame walk on this thread
    /// handed out.
    static LAST_HANDED: std::cell::Cell<Option<QueuePosition>> = const { std::cell::Cell::new(None) };
}

/// Hands `collected` to the build that runs next on this thread.
pub(crate) fn set_current(collected: Option<Collected>) {
    CURRENT.with(|current| *current.borrow_mut() = collected);
}

/// The collected prefix handed to this thread's build, if any.
pub(crate) fn take_current() -> Option<Collected> {
    CURRENT.with(|current| current.borrow_mut().take())
}

/// Records the place after the last transaction a walk handed out.
pub(crate) fn note_handed(at: QueuePosition) {
    LAST_HANDED.with(|last| last.set(Some((at.0, at.1 + 1))));
}

/// Forgets the last handed place (a build is starting).
pub(crate) fn reset_handed() {
    LAST_HANDED.with(|last| last.set(None));
}

/// The place after the last transaction a walk on this thread handed out.
pub(crate) fn last_handed() -> Option<QueuePosition> {
    LAST_HANDED.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::{chain_refusal_from, threads_refusal_from};

    #[test]
    fn the_split_is_refused_on_profile1_outside_the_bench_and_without_a_count() {
        let refusal = |profile1: bool, threads: Option<&str>, off: &str| {
            threads_refusal_from(profile1, |name| match name {
                "N42_PREFIX_AHEAD_THREADS" => threads.map(str::to_owned),
                name => (name != off).then(|| "1".to_owned()),
            })
        };
        assert_eq!(refusal(false, Some("8"), ""), None);
        assert_eq!(refusal(true, None, ""), None);
        assert!(refusal(true, Some("8"), "").is_some());
        for needed in ["N42_BENCH_UNSAFE", "N42_PREFIX_AHEAD"] {
            assert!(refusal(false, Some("8"), needed).is_some(), "{needed}");
        }
        for wrong in ["0", "33", "-1", "many", ""] {
            assert!(refusal(false, Some(wrong), "").is_some(), "{wrong}");
        }
    }

    #[test]
    fn the_chain_is_refused_on_profile1_and_outside_its_bench_shape() {
        let shape = [
            "N42_PREFIX_AHEAD_CHAIN",
            "N42_BENCH_UNSAFE",
            "N42_PREFIX_AHEAD",
            "N42_EXECUTE_AHEAD",
        ];
        let refusal = |profile1: bool, off: &str| {
            chain_refusal_from(profile1, |name| {
                (name != off && shape.contains(&name)).then(|| "1".to_owned())
            })
        };
        assert_eq!(refusal(false, ""), None);
        assert_eq!(refusal(true, "N42_PREFIX_AHEAD_CHAIN"), None);
        assert!(refusal(true, "").is_some());
        for needed in &shape[1..] {
            assert!(refusal(false, needed).is_some(), "{needed}");
        }
    }
}
