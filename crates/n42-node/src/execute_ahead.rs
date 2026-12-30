//! Perf branch (`N42_EXECUTE_AHEAD=1` with `N42_PREFIX_AHEAD=1` and the
//! sharded output, off by default): the next block's parallel run made while
//! this block finishes.
//!
//! An E=1 leader builds each block on the one it just built. Today the
//! child's batches start only once the parent is finished, emitted and the
//! child's build thread is up (~38 ms after the parent's batches). Those
//! batches only need the parent's state, which is final once the parent's
//! run has merged them (the sharded output) except for what the parent's
//! executor changes after them: its patch (fees, withdrawals, system calls).
//!
//! So right after its own run, a parent that took a full prefix launches its
//! child's run on a thread of its own: the candidates prefix-ahead collects
//! from where the parent's walk ended, run over the parent's shards laid on
//! the state the parent itself read (`n42_execution::ahead::OverDb`), with
//! the environment the child is expected to have. The child, when it takes
//! that prefix, takes the run as well and adopts it in place of its own
//! batches only if
//! - its parent is the very block made from those shards,
//! - its candidates are exactly the run's (the prefix taken unchanged),
//! - its direct path is the run's (`DirectTransfers::same_as`), and
//! - `n42_execution::ahead::check_run` passes: every candidate applied
//!   directly, none skipped, none of the run's accounts in the parent's
//!   patch, the parent's hash not read.
//!
//! Otherwise the child runs its batches as it does without the switch. The
//! run made ahead never touches the pool, the frame queue, the nonce view
//! or any store: discarding it leaves nothing behind.

use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Instant,
};

use alloy_primitives::{Address, B256};
use n42_execution::{
    N42EvmConfig,
    direct_transfer::DirectTransfers,
    parallel_build::{self, LateParts, ParallelRun, Refused},
    sharded_output::ShardedOutput,
};
use n42_twig_core::qmdb_compat::QmdbOperation;
use reth_evm::database::StateProviderDatabase;
use reth_storage_api::{StateProvider as _, StateProviderBox};

use crate::{frame_queue::QueuePosition, prefix_ahead::Collected};

/// Whether runs are made ahead (`N42_EXECUTE_AHEAD=1`).
pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_EXECUTE_AHEAD").is_ok_and(|v| v == "1"))
}

/// Why this node must not start with `N42_EXECUTE_AHEAD=1`, or `None` when
/// it may (or the switch is off): a bench-only switch, never on a Profile-1
/// genesis, and meaningful only on the sharded output with the prefix
/// collected ahead.
pub fn refusal(profile1_node: bool) -> Option<String> {
    if let Some(refusal) = crate::prefix_ahead::chain_refusal(profile1_node)
        .or_else(|| crate::prefix_ahead::threads_refusal(profile1_node))
        .or_else(|| crate::frame_queue::lock_refusal(profile1_node))
        .or_else(|| n42_consensus_service::orchestrator::own_link::refusal(profile1_node))
        .or_else(|| n42_consensus_service::coded::refusal(profile1_node))
        .or_else(|| parts_refusal_from(profile1_node, |name| std::env::var(name).ok()))
        .or_else(|| root_refusal_from(profile1_node, |name| std::env::var(name).ok()))
    {
        return Some(refusal);
    }
    let var = |name: &str| std::env::var(name).ok();
    if var("N42_EXECUTE_AHEAD").as_deref() != Some("1") {
        return None;
    }
    let refuse = |why: &str| Some(format!("N42_EXECUTE_AHEAD refused: {why}"));
    if var("N42_BENCH_UNSAFE").as_deref() != Some("1") {
        return refuse("a bench-only switch; set N42_BENCH_UNSAFE=1");
    }
    if profile1_node {
        return refuse("the genesis is Profile 1");
    }
    if var("N42_E1_SHARDED_OUTPUT").as_deref() != Some("1")
        || var("N42_PREFIX_AHEAD").as_deref() != Some("1")
    {
        return refuse("needs N42_E1_SHARDED_OUTPUT=1 and N42_PREFIX_AHEAD=1");
    }
    None
}

const PARTS_SWITCH: &str = "N42_COMMIT_INFOS_AHEAD";

/// Whether a run made ahead also gathers what its commit needs of each
/// transfer (`N42_COMMIT_INFOS_AHEAD=1`, off by default): gas sums, hashes,
/// types and fees, which depend on the results, the transactions and the
/// base fee alone. They live in the run and are dropped with it.
fn parts_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(PARTS_SWITCH).is_ok_and(|v| v == "1"))
}

const ROOT_SWITCH: &str = "N42_ROOT_EARLIER";

/// Whether a block's root job starts earlier (`N42_ROOT_EARLIER=1`, off by
/// default): a run made ahead also makes and sorts the QMDB operations of
/// its own shards, which live in the run and are dropped with it, and the
/// parent's QMDB commit frees what it displaced after it is done, on a
/// thread of its own.
pub(crate) fn root_earlier() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(ROOT_SWITCH).is_ok_and(|v| v == "1"))
}

fn root_refusal_from(profile1_node: bool, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    refusal_from(ROOT_SWITCH, &["N42_EXECUTE_AHEAD", "N42_ROOT_OPS_EARLY"], profile1_node, var)
}

fn parts_refusal_from(profile1_node: bool, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let needs = ["N42_EXECUTE_AHEAD", "N42_COMMIT_ONE_PASS", "N42_EARLY_FINISH", "N42_COMMIT_PARALLEL_INFOS"];
    refusal_from(PARTS_SWITCH, &needs, profile1_node, var)
}

fn refusal_from(
    switch: &str,
    needs: &[&str],
    profile1_node: bool,
    var: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let on = |name: &str| var(name).as_deref() == Some("1");
    if !on(switch) {
        return None;
    }
    let refuse = |why: &str| Some(format!("{switch} refused: {why}"));
    if !on("N42_BENCH_UNSAFE") {
        return refuse("a bench-only switch; set N42_BENCH_UNSAFE=1");
    }
    if profile1_node {
        return refuse("the genesis is Profile 1");
    }
    needs
        .iter()
        .find(|name| !on(name))
        .and_then(|name| refuse(&format!("needs {name}=1")))
}

/// Opens the state after a block, as the builder's own reads do
/// (`build_on_output::parent_state`). Set once by the payload builder.
pub(crate) type Opener =
    Box<dyn Fn(B256) -> reth_provider::ProviderResult<StateProviderBox> + Send + Sync>;

static OPENER: OnceLock<Opener> = OnceLock::new();

/// Installs the state opener runs made ahead read through.
pub(crate) fn register_opener(open: Opener) {
    let _ = OPENER.set(open);
}

/// The pool runs made ahead take: `N42_EXECUTE_AHEAD_THREADS` threads (32
/// by default) of their own, so that the parent's finish keeps the build
/// pool; 0 runs them on the build pool.
fn ahead_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("N42_EXECUTE_AHEAD_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(32)
            .min(128);
        (threads > 0).then(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("n42-ahead-{i}"))
                .build()
                .expect("a thread pool for runs made ahead")
        })
    })
    .as_ref()
}

type EvmTx = n42_execution::parallel_build::EvmTxOf<N42EvmConfig>;

/// A run made ahead, with what it ran on.
struct Made {
    collected: Collected,
    run: Result<ParallelRun<N42EvmConfig>, Refused>,
    parts: Option<LateParts>,
    /// The sorted QMDB operations of the run's shards, when made ahead.
    operations: Option<Vec<QmdbOperation>>,
    direct: Option<DirectTransfers<EvmTx>>,
    asked_hidden: bool,
    run_us: u64,
    done: Instant,
}

struct Pending {
    start: QueuePosition,
    shards: Arc<ShardedOutput>,
    launched: Instant,
    job: JoinHandle<Option<Made>>,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

/// A run made ahead, handed from the walk that took its prefix to the run
/// of the same build (on the same thread).
pub(crate) struct Taken {
    shards: Arc<ShardedOutput>,
    run: Result<ParallelRun<N42EvmConfig>, Refused>,
    /// What the commit needs of the run's transfers, when gathered ahead.
    parts: Option<LateParts>,
    /// The sorted QMDB operations of the run's shards, when made ahead.
    operations: Option<Vec<QmdbOperation>>,
    direct: Option<DirectTransfers<EvmTx>>,
    asked_hidden: bool,
    candidates: usize,
    /// The child's take, from the launch (µs).
    lead_us: u64,
    /// How long the take waited for the run (µs; 0 when it was done).
    wait_us: u64,
    run_us: u64,
}

/// An adopted run, with what was made ahead of it.
pub(crate) struct Adopted {
    pub(crate) run: ParallelRun<N42EvmConfig>,
    pub(crate) parts: Option<LateParts>,
    pub(crate) operations: Option<Vec<QmdbOperation>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Taken>> = const { RefCell::new(None) };
}

/// The inputs of a child's environment that its parent knows once its run is
/// done.
pub(crate) struct ChildEnv<'a> {
    /// The parent's own parent, whose state the parent read.
    pub grandparent: &'a reth_primitives_traits::SealedHeader,
    /// The parent's environment inputs.
    pub parent_attributes: &'a reth_evm::NextBlockEnvAttributes,
    /// The parent's base fee.
    pub parent_base_fee: u64,
    /// The parent's gas, as its header will carry it.
    pub parent_gas_used: u64,
}

/// The child's expected environment: the parent's header as far as it is
/// known (what the child's base fee and limits derive from), the child's
/// inputs the parent's. Only the direct path's values matter, and the child
/// compares those before adopting; a wrong guess is a rejection.
fn child_env(
    evm_config: &N42EvmConfig,
    env: &ChildEnv<'_>,
) -> Option<reth_evm::EvmEnvFor<N42EvmConfig>> {
    use reth_evm::ConfigureEvm as _;
    let attributes = env.parent_attributes;
    let mut parent = env.grandparent.header().clone();
    parent.parent_hash = env.grandparent.hash();
    parent.number = env.grandparent.number + 1;
    parent.timestamp = attributes.timestamp;
    parent.gas_limit = attributes.gas_limit;
    parent.gas_used = env.parent_gas_used;
    parent.base_fee_per_gas = Some(env.parent_base_fee);
    parent.beneficiary = attributes.suggested_fee_recipient;
    let next = reth_evm::NextBlockEnvAttributes {
        timestamp: attributes.timestamp + 1,
        suggested_fee_recipient: attributes.suggested_fee_recipient,
        prev_randao: attributes.prev_randao,
        gas_limit: attributes.gas_limit,
        parent_beacon_block_root: attributes.parent_beacon_block_root,
        withdrawals: None,
        extra_data: attributes.extra_data.clone(),
        slot_number: attributes.slot_number.map(|slot| slot + 1),
    };
    evm_config.next_evm_env(&parent, &next).ok()
}

/// Launches the run of the child whose prefix prefix-ahead collects from
/// `start`, on the parent's `shards`; replaces one not taken.
pub(crate) fn launch(
    evm_config: &N42EvmConfig,
    env: ChildEnv<'_>,
    start: QueuePosition,
    shards: Arc<ShardedOutput>,
) {
    let Some(opener) = OPENER.get() else { return };
    let Some(child_env) = child_env(evm_config, &env) else {
        metrics::counter!("n42_execute_ahead_total", "outcome" => "no-env").increment(1);
        return;
    };
    let evm_config = evm_config.clone();
    let grandparent = env.grandparent.hash();
    let parent_number = env.grandparent.number + 1;
    let layer = Arc::clone(&shards);
    let job = std::thread::Builder::new()
        .name("execute-ahead".into())
        .spawn(move || {
            let mut collected = crate::prefix_ahead::take(crate::frame_queue::FrameQueue::global(), start)?;
            let started = Instant::now();
            let count = collected.candidates.len();
            let consensus = match collected
                .converted
                .take()
                .filter(|slots| slots.len() == count)
            {
                Some(slots) => slots,
                None => (0..count).map(|_| OnceLock::new()).collect(),
            };
            let candidates = &collected.candidates;
            let convert = |i: usize| {
                let tx = consensus[i].get_or_init(|| candidates[i].to_consensus());
                reth_primitives_traits::Recovered::new_unchecked(
                    n42_tx_types::execution::evm_tx_of(tx.inner()),
                    tx.signer(),
                )
            };
            let beneficiary = child_env.block.beneficiary;
            if let Some(groups) = &collected.groups {
                n42_execution::parallel_common::set_pre_partition(
                    count,
                    beneficiary,
                    groups.clone(),
                );
            }
            let asked = Arc::new(AtomicBool::new(false));
            let open = || {
                let inner = opener(grandparent).ok()?;
                Some(n42_execution::ahead::OverDb::hiding(
                    Arc::clone(&layer),
                    StateProviderDatabase::new(inner.into_evm_state_provider()),
                    parent_number,
                    Arc::clone(&asked),
                ))
            };
            let direct =
                DirectTransfers::for_env(&child_env, n42_execution::direct_transfer::shape_of);
            let batch_config = parallel_build::batch_config(&evm_config);
            let execute = || {
                parallel_build::execute_batches_sharded(
                    &batch_config,
                    &child_env,
                    &collected.keys,
                    &convert,
                    &open,
                    direct.as_ref(),
                )
            };
            let base_fee: u64 = child_env.block.basefee.saturating_to();
            let mut run_us = 0;
            let mut execute = || {
                let run = execute();
                run_us = started.elapsed().as_micros() as u64;
                let whole = run.as_ref().ok().filter(|run| {
                    parts_enabled() && run.skipped.is_empty() && run.executed.len() == count
                });
                let parts = whole.and_then(|run| {
                    let info = |index: usize, gas_used: u64| {
                        crate::parallel_payload::transfer_info(consensus[index].get(), base_fee, gas_used)
                    };
                    parallel_build::late_parts(&run.executed, base_fee, info).ok()
                });
                (run, parts)
            };
            let (run, parts) = match ahead_pool() {
                Some(pool) => n42_execution::parallel_common::with_run_pool(pool, execute),
                None => execute(),
            };
            let operations = run
                .as_ref()
                .ok()
                .and_then(|run| run.sharded.as_ref())
                .filter(|_| root_earlier())
                .map(|shards| match ahead_pool() {
                    Some(pool) => pool.install(|| crate::parallel_payload::early_operations(shards)),
                    None => crate::parallel_payload::early_operations(shards),
                });
            // Nothing made ahead for this thread may reach a later run on it.
            let _ = n42_execution::parallel_common::take_pre_partition(count, beneficiary);
            collected.converted = Some(consensus);
            Some(Made {
                collected,
                run,
                parts,
                operations,
                direct,
                asked_hidden: asked.load(Ordering::Relaxed),
                run_us,
                done: Instant::now(),
            })
        });
    let job = match job {
        Ok(job) => job,
        Err(error) => {
            tracing::debug!(target: "n42::payload", %error, "execute-ahead thread not started");
            return;
        }
    };
    let replaced = PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(Pending {
            start,
            shards,
            launched: Instant::now(),
            job,
        });
    metrics::counter!("n42_execute_ahead_total", "outcome" => "launched").increment(1);
    if replaced.is_some() {
        // A run its child never took (another parent was built, or the
        // child's walk started elsewhere): dropped when it ends.
        metrics::counter!("n42_execute_ahead_total", "outcome" => "discarded").increment(1);
        tracing::info!(target: "n42::payload", "N42_EXECUTE_AHEAD: a run made ahead was never taken, discarded");
    }
}

/// The prefix collected from `start` with the run made ahead on it, when one
/// was launched there: the prefix is returned, the run kept for
/// [`take_current`] on this thread.
pub(crate) fn take(start: QueuePosition) -> Option<Collected> {
    CURRENT.with(|current| current.borrow_mut().take());
    let pending = PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_if(|pending| pending.start == start)?;
    let taken_at = Instant::now();
    let lead_us = taken_at.duration_since(pending.launched).as_micros() as u64;
    let made = pending.job.join().ok().flatten()?;
    let wait_us = made.done.saturating_duration_since(taken_at).as_micros() as u64;
    let candidates = made.collected.candidates.len();
    CURRENT.with(|current| {
        *current.borrow_mut() = Some(Taken {
            shards: pending.shards,
            run: made.run,
            parts: made.parts,
            operations: made.operations,
            direct: made.direct,
            asked_hidden: made.asked_hidden,
            candidates,
            lead_us,
            wait_us,
            run_us: made.run_us,
        })
    });
    Some(made.collected)
}

/// The run [`take`] kept on this thread, taken.
pub(crate) fn take_current() -> Option<Taken> {
    CURRENT.with(|current| current.borrow_mut().take())
}

/// Why a run made ahead was not adopted, besides `check_run`'s reasons.
fn reject(reason: &'static str, taken: &Taken, address: Option<Address>) {
    metrics::counter!("n42_execute_ahead_total", "outcome" => "rejected", "reason" => reason)
        .increment(1);
    tracing::info!(
        target: "n42::payload",
        reason,
        address = ?address,
        lead_us = taken.lead_us,
        wait_us = taken.wait_us,
        run_us = taken.run_us,
        "N42_EXECUTE_AHEAD: run made ahead rejected"
    );
}

impl Taken {
    /// The run, if the child (on `parent`, with `candidates` candidates,
    /// all of the prefix it took, the direct path `direct` and `base_fee`)
    /// adopts it, with the parts gathered ahead if they are for that fee.
    pub(crate) fn adopt(
        self,
        parent: B256,
        candidates: usize,
        whole_prefix: bool,
        direct: Option<&DirectTransfers<EvmTx>>,
        base_fee: u64,
    ) -> Option<Adopted> {
        if !whole_prefix || candidates != self.candidates {
            reject("cands", &self, None);
            return None;
        }
        match (self.direct.as_ref(), direct) {
            (Some(ours), Some(theirs)) if ours.same_as(theirs) => {}
            _ => {
                reject("env", &self, None);
                return None;
            }
        }
        let block = match crate::build_on_output::sealed(parent).map(|sealed| match &sealed.state {
            crate::build_on_output::SealedState::Sharded(block) => Some(Arc::clone(block)),
            crate::build_on_output::SealedState::Output(_) => None,
        }) {
            Some(Some(block)) if Arc::ptr_eq(block.shards_shared(), &self.shards) => block,
            _ => {
                reject("parent", &self, None);
                return None;
            }
        };
        let run = match &self.run {
            Ok(run) => run,
            Err(_) => {
                reject("refused", &self, None);
                return None;
            }
        };
        if let Err(rejected) = n42_execution::ahead::check_run(
            run,
            candidates,
            block.patched().map(|(address, _)| *address),
            self.asked_hidden,
        ) {
            let address = match rejected {
                n42_execution::ahead::Rejected::Patched(address) => Some(address),
                _ => None,
            };
            reject(rejected.label(), &self, address);
            return None;
        }
        metrics::counter!("n42_execute_ahead_total", "outcome" => "adopted").increment(1);
        let parts = self.parts.and_then(|parts| parts.made_for(base_fee, candidates));
        tracing::info!(
            target: "n42::payload",
            lead_us = self.lead_us,
            wait_us = self.wait_us,
            run_us = self.run_us,
            candidates,
            parts = parts.is_some(),
            operations = self.operations.is_some(),
            "N42_EXECUTE_AHEAD: run made ahead adopted"
        );
        let operations = self.operations;
        self.run.ok().map(|run| Adopted { run, parts, operations })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_switch_needs_the_bench_and_its_companions() {
        let refusal = |profile1: bool, off: &str| {
            parts_refusal_from(profile1, |name| (name != off).then(|| "1".to_owned()))
        };
        assert_eq!(refusal(false, ""), None);
        assert_eq!(refusal(true, PARTS_SWITCH), None);
        assert!(refusal(true, "").is_some());
        for name in ["N42_BENCH_UNSAFE", "N42_EXECUTE_AHEAD", "N42_COMMIT_ONE_PASS", "N42_EARLY_FINISH", "N42_COMMIT_PARALLEL_INFOS"] {
            assert!(refusal(false, name).is_some_and(|why| why.contains(name)), "{name}");
        }
    }

    #[test]
    fn the_root_switch_needs_the_bench_and_its_companions() {
        let refusal = |profile1: bool, off: &str| {
            root_refusal_from(profile1, |name| (name != off).then(|| "1".to_owned()))
        };
        assert_eq!(refusal(false, ""), None);
        assert_eq!(refusal(true, ROOT_SWITCH), None);
        assert!(refusal(true, "").is_some());
        for name in ["N42_BENCH_UNSAFE", "N42_EXECUTE_AHEAD", "N42_ROOT_OPS_EARLY"] {
            assert!(refusal(false, name).is_some_and(|why| why.contains(name)), "{name}");
        }
    }
}
