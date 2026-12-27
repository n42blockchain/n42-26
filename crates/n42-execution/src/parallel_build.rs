//! The parallel transfer step: a block's plain transfers executed in sender
//! batches beside each other, and handed to the block's own executor.
//!
//! Lifted from n42-rs `crates/n42/engine-types/src/parallel_build.rs` and cut
//! to what this chain runs: the batches, the cache half, the receipts'
//! commit and the follower's import. The partition
//! ([`crate::parallel_common::partition_by_sender`]), the refusal of a sender
//! rather than of its group, the candidate identity check, the touched
//! accounts and the restored-slot record are this chain's.
//!
//! A block's plain transfers are partitioned by sender, the groups packed
//! into batches ([`crate::parallel_common::batch_groups`]), and each batch
//! runs on the build pool over its own view of the parent's state, its
//! changes folded into a [`BatchState`]. A transfer the EVM refuses (a nonce
//! that is not the sender's, a balance short, a recipient whose code ran) is
//! skipped with every later transfer of its sender in that batch, and left
//! to the serial loop. The batches' bundles are merged
//! ([`crate::graft_fold::merge_batches`]); [`commit_run`] writes the merged
//! accounts into the block executor's overlay (the cache half), commits the
//! transfers' receipts in candidate order, and hands the merge to the
//! executor so that `finish` folds it into the block's bundle (the bundle
//! half, [`crate::graft_fold::fold_into`]).
//!
//! Nothing here validates a header, a signature or a certificate, and
//! neither a run nor its commit means a block has passed consensus.

use crate::{
    batch_state::{BatchState, Unsupported},
    direct_transfer::{DirectTransfers, Layered, Step},
    graft_fold::{FoldRefused, MergedBatches},
    parallel_common::{batch_groups, build_pool, partition_by_sender, NotParallel},
    restored_slots::TrackingExecutor,
    N42EvmConfig,
};
use alloy_consensus::transaction::TxHashRef;
use alloy_primitives::{Address, B256};
use evm2::{block::ethereum::EthTransactionResultWithState, evm::AccountInfo};
use n42_tx_types::{Block, N42TxEnvelope, N42TxType, Receipt};
use reth_evm::{
    execute::{BlockExecutionOutput, BlockExecutor},
    BlockExecutorFactory, ConfigureEvm, Evm as _, EvmEnv as _, EvmEnvFor,
};
use reth_primitives_traits::{Recovered, RecoveredBlock};

/// The EVM type family a configuration's executors run on.
pub type TypesOf<C> = <<C as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::EvmTypes;

/// The transaction type a configuration's EVM executes.
pub type EvmTxOf<C> = <TypesOf<C> as evm2::EvmTypesHost>::Tx;

/// One transfer the batches executed: its index among the candidates and the
/// EVM's result, for its receipt. Its state changes are in its batch's
/// bundle.
#[derive(Debug)]
pub struct Executed<C: ConfigureEvm> {
    /// Index into the candidates.
    pub index: usize,
    /// The EVM's result.
    pub result: evm2::TxResult<TypesOf<C>>,
}

/// The run's phase timings, in milliseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Phases {
    /// Partitioning the candidates by sender and packing the batches.
    pub partition_ms: u64,
    /// The batches' execution on the worker pool, wall time, with the merge
    /// of each batch's bundle as it finished.
    pub groups_ms: u64,
    /// Of `groups_ms`: opening the parent's state, summed over the batches.
    pub open_ms_sum: u64,
    /// Of `groups_ms`: the transfers themselves (reads included), summed
    /// over the batches.
    pub run_ms_sum: u64,
    /// Of `groups_ms`: each batch's bundle, summed.
    pub batch_merge_ms_sum: u64,
    /// The longest batch, wall time.
    pub batch_ms_max: u64,
    /// After the last batch: the merge's reverts made one sorted set and the
    /// batches' results placed in candidate order.
    pub collect_ms: u64,
    /// The batches' bundles merged, on the calling thread: each as its batch
    /// finished (inside `groups_ms`), then the reverts' set (inside
    /// `collect_ms`).
    pub merge_ms: u64,
    /// From the run's entry to its return, wall time (the drops of its
    /// locals at the return are not in it).
    pub inner_ms: u64,
    /// How many sender groups there were.
    pub groups: usize,
    /// How many batches of groups ran.
    pub batches: usize,
    /// Transfers the direct path applied.
    pub direct_hits: u64,
    /// Transactions run on the EVM in batches the direct path was offered.
    pub direct_delegated: u64,
}

/// What [`execute_batches`] produced.
#[derive(Debug)]
pub struct ParallelRun<C: ConfigureEvm> {
    /// The executed transfers in candidate order, the order they take in the
    /// block.
    pub executed: Vec<Executed<C>>,
    /// Candidates the EVM refused, with every later one of the same sender
    /// in its batch: left to the serial loop, in candidate order.
    pub skipped: Vec<usize>,
    /// The batches' changes, merged and checked (empty when `sharded`).
    pub merged: MergedBatches,
    /// The batches' changes kept apart and indexed by shard, in place of
    /// `merged` ([`execute_batches_sharded`]).
    pub sharded: Option<crate::sharded_output::ShardedOutput>,
    /// Accounts the transfers touched and left unchanged, for the block's
    /// bundle (`restored_slots`).
    pub touched: Vec<(Address, AccountInfo)>,
    /// Phase timings.
    pub phases: Phases,
}

/// Why the parallel step gave the block to the serial path.
#[derive(Debug)]
pub enum Refused {
    /// The candidates could not be partitioned or a batch could not run.
    NotParallel(NotParallel),
    /// A batch made a change the batch state does not model.
    Unsupported(Unsupported),
    /// The batches' bundles could not be merged, or the fold refused them.
    Fold(FoldRefused),
    /// The block executor's overlay already holds an account the batches
    /// changed at a value other than the one they started from (a
    /// pre-execution system call changed it).
    Cache(Address),
    /// A receipt's commit failed after the cache half was written: the
    /// executor is left part-way and cannot go on.
    Commit(String),
    /// The block's rules are not the ones the batches reproduce (Amsterdam's
    /// transfer gas and block access list).
    Fork,
    /// The transaction at this index does not fit the block's remaining gas
    /// at its position: the stock import refuses the block.
    InclusionGas(usize),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotParallel(err) => err.fmt(f),
            Self::Unsupported(err) => err.fmt(f),
            Self::Fold(err) => err.fmt(f),
            Self::Cache(address) => write!(f, "the executor already holds {address} at another value"),
            Self::Commit(err) => write!(f, "a receipt's commit failed: {err}"),
            Self::Fork => write!(f, "the block's fork is not one the batches reproduce"),
            Self::InclusionGas(i) => write!(f, "transaction {i}'s gas limit is over the block's remaining gas"),
        }
    }
}

impl std::error::Error for Refused {}

impl Refused {
    /// A short name for the per-block line and the metric's label.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::NotParallel(_) => "not-parallel",
            Self::Unsupported(_) => "unsupported-change",
            Self::Fold(_) => "merge-refused",
            Self::Cache(_) => "cache-conflict",
            Self::Commit(_) => "commit-failed",
            Self::Fork => "fork",
            Self::InclusionGas(_) => "inclusion-gas",
        }
    }

    /// Whether the block executor was left as it was: the caller can go on
    /// with it serially. Only a failed commit leaves it part-way.
    pub const fn executor_untouched(&self) -> bool {
        !matches!(self, Self::Commit(_))
    }
}

fn same_account(a: &AccountInfo, b: &AccountInfo) -> bool {
    a.balance == b.balance && a.nonce == b.nonce && a.code_hash == b.code_hash
}

/// The cache half: the merged accounts written into the block executor's
/// overlay at their post-batch values, so that whatever runs after them
/// (the serial loop, the withdrawals, the post-block system calls) reads
/// them there and starts from where the batches left them. Refused, with
/// nothing written, when the overlay already holds one of them at a value
/// other than the parent's the batches started from: the batches' changes
/// would then not be the block's.
pub fn install_cache<X>(overlay: &mut evm2::evm::CacheDB<X>, merged: &MergedBatches) -> Result<usize, Address> {
    let addresses: Vec<Address> = merged.accounts().map(|(address, _)| *address).collect();
    install_entries(overlay, merged, addresses.iter().copied(), true)
}

/// [`install_cache`]'s check for every merged account, and its write for the
/// merged accounts among `addresses` only.
pub fn install_cache_only<X>(
    overlay: &mut evm2::evm::CacheDB<X>,
    merged: &MergedBatches,
    addresses: &[Address],
) -> Result<usize, Address> {
    // The overlay holds a handful of accounts here (the system calls'), so
    // they are looked up among the merged ones rather than the reverse.
    for (address, held) in &overlay.cache.accounts {
        if let Some(original) = merged.original(address)
            && !agrees(held.as_ref(), original)
        {
            return Err(*address);
        }
    }
    install_entries(overlay, merged, addresses.iter().copied(), false)
}

fn agrees(held: Option<&AccountInfo>, original: Option<&AccountInfo>) -> bool {
    match (held, original) {
        (Some(held), Some(original)) => same_account(held, original),
        (None, None) => true,
        // Loaded as absent and absent in the parent read alike.
        (Some(held), None) => held.is_empty(),
        (None, Some(original)) => original.is_empty(),
    }
}

fn install_entries<X>(
    overlay: &mut evm2::evm::CacheDB<X>,
    merged: &MergedBatches,
    addresses: impl Iterator<Item = Address> + Clone,
    check: bool,
) -> Result<usize, Address> {
    if check {
        for address in addresses.clone() {
            let Some(original) = merged.original(&address) else { continue };
            if let Some(held) = overlay.cache.accounts.get(&address)
                && !agrees(held.as_ref(), original)
            {
                return Err(address);
            }
        }
    }
    let mut written = 0;
    for address in addresses {
        if let Some(info) = merged.get(&address) {
            overlay.insert_account_info(&address, info.clone());
            written += 1;
        }
    }
    Ok(written)
}

/// The gas of a plain transfer: what every transfer the batches keep used.
pub const TRANSFER_GAS: u64 = 21_000;

/// The stock executor's inclusion check (`validate_transaction_gas_limit`,
/// which `commit_transaction` does not run, so the batches' receipts skip
/// it): a transaction's gas limit (capped by EIP-7825) against the block's
/// remaining gas at its position. With EIP-8037 the block keeps two
/// counters: the capped limit must fit the regular gas left and the whole
/// limit the state gas left.
#[derive(Debug, Clone, Copy)]
pub struct InclusionGas {
    block_gas_limit: u64,
    tx_gas_limit_cap: u64,
    separate_block_gas: bool,
}

/// Gas a block has used so far, per the stock executor's counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockGasUsed {
    /// Receipt gas (the only counter before EIP-8037).
    pub cumulative: u64,
    /// EIP-8037 regular (execution) gas.
    pub regular: u64,
    /// EIP-8037 state gas.
    pub state: u64,
}

impl BlockGasUsed {
    fn add(self, used: Self) -> Self {
        Self {
            cumulative: self.cumulative.saturating_add(used.cumulative),
            regular: self.regular.saturating_add(used.regular),
            state: self.state.saturating_add(used.state),
        }
    }
}

impl InclusionGas {
    /// The check for a block on `version` with `block_gas_limit`.
    pub fn of(version: &evm2::Version, block_gas_limit: u64) -> Self {
        Self::new(block_gas_limit, version.tx_gas_limit_cap, version.feature(evm2::EvmFeatures::EIP8037))
    }

    /// The check from its parts.
    pub const fn new(block_gas_limit: u64, tx_gas_limit_cap: u64, separate_block_gas: bool) -> Self {
        Self { block_gas_limit, tx_gas_limit_cap, separate_block_gas }
    }

    /// `validate_transaction_gas_limit` with `used` gas so far.
    pub const fn fits(&self, gas_limit: u64, used: BlockGasUsed) -> bool {
        let regular_limit = if gas_limit < self.tx_gas_limit_cap { gas_limit } else { self.tx_gas_limit_cap };
        if self.separate_block_gas {
            regular_limit <= self.block_gas_limit.saturating_sub(used.regular)
                && gas_limit <= self.block_gas_limit.saturating_sub(used.state)
        } else {
            regular_limit <= self.block_gas_limit.saturating_sub(used.cumulative)
        }
    }

    /// The check over transactions in block order from an empty block, each
    /// as (index, gas limit, gas used). `Err` names the first that does not
    /// fit.
    pub fn check(&self, spent: impl IntoIterator<Item = (usize, u64, BlockGasUsed)>) -> Result<(), usize> {
        let mut used = BlockGasUsed::default();
        for (index, gas_limit, tx) in spent {
            if !self.fits(gas_limit, used) {
                return Err(index);
            }
            used = used.add(tx);
        }
        Ok(())
    }
}

/// Which merged accounts the cache half writes into the executor's overlay.
#[derive(Debug, Clone, Copy)]
pub enum CacheScope<'a> {
    /// Every one: whatever runs after the batches may read any of them (a
    /// serial loop).
    All,
    /// Only these: after the batches only the block's end runs, which reads
    /// the withdrawal recipients and the system contracts -- never another
    /// batch account, the merge refuses code. An account the end reads that
    /// is not written here makes the fold refuse (`Stale`).
    Only(&'a [Address]),
}

/// The gas [`commit_run`] committed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Committed {
    /// Gas used, as the receipts cumulate it.
    pub gas_used: u64,
    /// Regular gas used, for the block's capacity.
    pub regular_gas_used: u64,
    /// State gas used, for the block's capacity.
    pub state_gas_used: u64,
}

/// Hands a run to the block executor: the cache half, then each executed
/// transfer's receipt and gas in block order (a commit with an empty write
/// set: the state is in the merge; its hash goes into the restored-slot
/// record), then the merge and the touched accounts for `finish` to fold.
/// The batches must have run on this executor's exact pre-transaction state,
/// and nothing may have been committed before them. Refused with nothing
/// changed when the cache half is ([`Refused::Cache`]); a
/// [`Refused::Commit`] leaves the executor part-way.
pub fn commit_run<'a, E, T>(
    executor: &mut TrackingExecutor<E>,
    executed: impl IntoIterator<Item = (B256, N42TxType, evm2::TxResult<T>)>,
    merged: MergedBatches,
    touched: Vec<(Address, AccountInfo)>,
    cache: CacheScope<'_>,
) -> Result<Committed, Refused>
where
    T: evm2::EvmTypes<TxResultExt: Default>,
    E: BlockExecutor<
            Evm = evm2::Evm<'a, T>,
            TransactionResultWithState = EthTransactionResultWithState<T, N42TxType>,
        >,
    E::Transaction: TxHashRef,
{
    if !executor.receipts().is_empty() || executor.has_pending_fold() {
        return Err(Refused::NotParallel(NotParallel::Failed(
            0,
            "a transfer batch must precede the serial transactions".to_owned(),
        )));
    }
    let overlay = executor.evm_mut().overlay_db_mut();
    match cache {
        CacheScope::All => install_cache(overlay, &merged),
        CacheScope::Only(addresses) => install_cache_only(overlay, &merged, addresses),
    }
    .map_err(Refused::Cache)?;
    let mut committed = Committed::default();
    for (hash, tx_type, result) in executed {
        let detached = evm2::TxResultWithState::<T> { result, ..Default::default() };
        let out = executor
            .commit_preexecuted_transfer(hash, EthTransactionResultWithState::new(detached, tx_type, 0))
            .map_err(|err| Refused::Commit(err.to_string()))?;
        committed.gas_used += out.tx_gas_used();
        committed.regular_gas_used += out.regular_gas_used();
        committed.state_gas_used += out.state_gas_used();
    }
    executor.set_pending_fold(merged, touched);
    Ok(committed)
}

/// Hands a sharded run's transfers to the block executor without their
/// state ([`execute_batches_sharded`]): their hashes, for the restored-slot
/// key, and nothing else. Their receipts are made here, in the order given
/// (the block's), on the worker pool, with the cumulative gas a commit one
/// after another gives them, by the executor's own receipt builder. The
/// caller puts them ahead of the finished output's receipts (there are
/// none: no transaction may follow) and adds `gas_used` to its gas.
/// Refused unless nothing was committed before.
pub fn commit_detached<E, T>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<(B256, N42TxType, evm2::TxResult<T>)>,
) -> Result<(Vec<Receipt>, Committed), Refused>
where
    E: BlockExecutor,
    T: evm2::EvmTypes,
    evm2::TxResult<T>: Send,
{
    use rayon::prelude::*;
    use reth_evm::{ReceiptBuilder as _, ReceiptBuilderCtx};
    let started = std::time::Instant::now();
    let mut committed = Committed::default();
    let mut cumulative = Vec::with_capacity(executed.len());
    for (_, _, result) in &executed {
        committed.gas_used += result.tx_gas_used();
        committed.regular_gas_used += result.execution_gas_spent();
        committed.state_gas_used += result.state_gas_spent();
        cumulative.push(committed.gas_used);
    }
    let gas_ms = started.elapsed().as_secs_f64() * 1000.0;
    executor
        .commit_detached_hashes(executed.iter().map(|(hash, _, _)| *hash))
        .map_err(|err| Refused::Commit(err.to_string()))?;
    let hashes_ms = started.elapsed().as_secs_f64() * 1000.0 - gas_ms;
    let receipts_started = std::time::Instant::now();
    let receipts = executed
        .into_par_iter()
        .with_min_len(2048)
        .zip(cumulative)
        .map(|((_, tx_type, result), cumulative_gas_used)| {
            crate::evm_config::N42ReceiptBuilder.build_receipt::<T>(ReceiptBuilderCtx {
                tx_type,
                result,
                cumulative_gas_used,
            })
        })
        .collect();
    if crate::batch_profile::enabled() {
        tracing::info!(target: "n42::payload", gas_ms, hashes_ms,
            receipts_ms = receipts_started.elapsed().as_secs_f64() * 1000.0,
            "N42_COMMIT_PROFILE: detached commit stages");
    }
    Ok((receipts, committed))
}

/// [`commit_detached`] in one parallel pass over the run's results, in
/// block order: `info` gives each executed candidate's hash, type and fee
/// (from its index and gas used), and its receipt is made from its result in
/// the same pass, so no result is moved on the caller's thread. Returns the
/// receipts, the committed gas and the fees' sum.
pub fn commit_detached_with<E, C, F>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<Executed<C>>,
    info: F,
) -> Result<(Vec<Receipt>, Committed, alloy_primitives::U256), Refused>
where
    E: BlockExecutor,
    C: ConfigureEvm,
    evm2::TxResult<TypesOf<C>>: Send,
    F: Fn(usize, u64) -> Result<(B256, N42TxType, alloy_primitives::U256), Refused> + Sync,
{
    use rayon::prelude::*;
    use reth_evm::{ReceiptBuilder as _, ReceiptBuilderCtx};
    let mut committed = Committed::default();
    let mut cumulative = Vec::with_capacity(executed.len());
    for executed in &executed {
        let result = &executed.result;
        committed.gas_used += result.tx_gas_used();
        committed.regular_gas_used += result.execution_gas_spent();
        committed.state_gas_used += result.state_gas_spent();
        cumulative.push(committed.gas_used);
    }
    let made: Vec<(B256, (alloy_primitives::U256, Receipt))> = build_pool().install(|| {
        executed
            .into_par_iter()
            .with_min_len(2048)
            .zip(cumulative)
            .map(|(executed, cumulative_gas_used)| {
                let (hash, tx_type, fee) = info(executed.index, executed.result.tx_gas_used())?;
                let receipt = crate::evm_config::N42ReceiptBuilder.build_receipt::<TypesOf<C>>(ReceiptBuilderCtx {
                    tx_type,
                    result: executed.result,
                    cumulative_gas_used,
                });
                Ok((hash, (fee, receipt)))
            })
            .collect::<Result<Vec<_>, Refused>>()
    })?;
    executor
        .commit_detached_hashes(made.iter().map(|(hash, _)| *hash))
        .map_err(|err| Refused::Commit(err.to_string()))?;
    let fees = made.iter().fold(alloy_primitives::U256::ZERO, |fees, (_, (fee, _))| fees + *fee);
    let receipts = build_pool().install(|| made.into_par_iter().with_min_len(2048).map(|(_, (_, receipt))| receipt).collect());
    Ok((receipts, committed, fees))
}

/// The receipts of a run committed by [`commit_detached_late`], made later
/// (beside the state root job) by [`LateReceipts::make`].
pub struct LateReceipts<C: ConfigureEvm> {
    executed: Vec<Executed<C>>,
    types: Vec<N42TxType>,
    cumulative: Vec<u64>,
}

impl<C: ConfigureEvm> LateReceipts<C>
where
    evm2::TxResult<TypesOf<C>>: Send,
{
    /// The receipts, in block order, made on the build pool.
    pub fn make(self) -> Vec<Receipt> {
        use rayon::prelude::*;
        use reth_evm::{ReceiptBuilder as _, ReceiptBuilderCtx};
        let Self { executed, types, cumulative } = self;
        build_pool().install(|| {
            executed
                .into_par_iter()
                .with_min_len(2048)
                .zip(types)
                .zip(cumulative)
                .map(|((executed, tx_type), cumulative_gas_used)| {
                    crate::evm_config::N42ReceiptBuilder.build_receipt::<TypesOf<C>>(ReceiptBuilderCtx {
                        tx_type,
                        result: executed.result,
                        cumulative_gas_used,
                    })
                })
                .collect()
        })
    }
}

/// Whether the late commit makes its hashes, types and fees' sum side by
/// side (`N42_COMMIT_PARALLEL_INFOS=1`, off by default).
pub fn commit_parallel_infos() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_COMMIT_PARALLEL_INFOS").is_ok_and(|v| v == "1"))
}

/// [`commit_detached_with`] without the receipts: the run's hashes are
/// recorded in the executor (so it can finish at once) and returned, with
/// the committed gas, the fees' sum and the work to make the receipts later.
pub fn commit_detached_late<E, C, F>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<Executed<C>>,
    info: F,
) -> Result<(LateReceipts<C>, Committed, alloy_primitives::U256, Vec<B256>), Refused>
where
    E: BlockExecutor,
    C: ConfigureEvm,
    evm2::TxResult<TypesOf<C>>: Send + Sync,
    F: Fn(usize, u64) -> Result<(B256, N42TxType, alloy_primitives::U256), Refused> + Sync,
{
    commit_detached_late_as(executor, executed, info, commit_parallel_infos())
}

/// The gas `executed` commits, and the gas used up to and with each.
fn gas_of<C: ConfigureEvm>(executed: &[Executed<C>]) -> (Committed, Vec<u64>) {
    let mut committed = Committed::default();
    let mut cumulative = Vec::with_capacity(executed.len());
    for executed in executed {
        let result = &executed.result;
        committed.gas_used += result.tx_gas_used();
        committed.regular_gas_used += result.execution_gas_spent();
        committed.state_gas_used += result.state_gas_spent();
        cumulative.push(committed.gas_used);
    }
    (committed, cumulative)
}

/// What [`commit_detached_late`] gathers of a run's transfers before it
/// touches the executor: made by [`late_parts`] from the results, the
/// transactions and the block's base fee alone.
pub struct LateParts {
    base_fee: u64,
    hashes: Vec<B256>,
    /// The executor's copy of `hashes`.
    kept: Vec<B256>,
    types: Vec<N42TxType>,
    cumulative: Vec<u64>,
    committed: Committed,
    fees: alloy_primitives::U256,
    /// Time taken by the gas sums, the infos and the copy (µs).
    took_us: [u64; 3],
}

impl LateParts {
    /// The parts, if they were made with `base_fee` and of `transfers`
    /// transfers; dropped otherwise.
    pub fn made_for(self, base_fee: u64, transfers: usize) -> Option<Self> {
        (self.base_fee == base_fee && self.hashes.len() == transfers).then_some(self)
    }
}

/// Gathers the [`LateParts`] of `executed`, whose fees `info` derives with
/// `base_fee`, side by side on the run's pool.
pub fn late_parts<C, F>(executed: &[Executed<C>], base_fee: u64, info: F) -> Result<LateParts, Refused>
where
    C: ConfigureEvm,
    evm2::TxResult<TypesOf<C>>: Send + Sync,
    F: Fn(usize, u64) -> Result<(B256, N42TxType, alloy_primitives::U256), Refused> + Sync,
{
    use rayon::prelude::*;
    let micros = |at: std::time::Instant| at.elapsed().as_micros() as u64;
    let at = std::time::Instant::now();
    let (committed, cumulative) = gas_of(executed);
    let gas_us = micros(at);
    let at = std::time::Instant::now();
    let pool = crate::parallel_common::run_pool();
    let infos = pool.install(|| {
        executed
            .par_iter()
            .with_min_len(2048)
            .map(|executed| info(executed.index, executed.result.tx_gas_used()))
            .collect::<Result<Vec<_>, Refused>>()
    })?;
    let (hashes, types, fees) = pool.install(|| {
        let infos = infos.par_iter().with_min_len(4096);
        let hashes: Vec<B256> = infos.clone().map(|(hash, _, _)| *hash).collect();
        let types: Vec<N42TxType> = infos.clone().map(|(_, tx_type, _)| *tx_type).collect();
        let fees = infos.map(|(_, _, fee)| *fee).reduce(|| alloy_primitives::U256::ZERO, |a, b| a + b);
        (hashes, types, fees)
    });
    let infos_us = micros(at);
    let at = std::time::Instant::now();
    let kept = pool.install(|| hashes.par_iter().with_min_len(4096).copied().collect::<Vec<B256>>());
    let took_us = [gas_us, infos_us, micros(at)];
    Ok(LateParts { base_fee, hashes, kept, types, cumulative, committed, fees, took_us })
}

/// The rest of [`commit_detached_late`]: records `parts`, gathered from
/// this very `executed`, in the executor.
#[allow(clippy::type_complexity)]
pub fn commit_late_parts<E, C>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<Executed<C>>,
    parts: LateParts,
) -> Result<(LateReceipts<C>, Committed, alloy_primitives::U256, Vec<B256>), Refused>
where
    E: BlockExecutor,
    C: ConfigureEvm,
{
    let LateParts { base_fee: _, hashes, kept, types, cumulative, committed, fees, took_us } = parts;
    let at = std::time::Instant::now();
    executor.commit_detached_hash_list(kept).map_err(|err| Refused::Commit(err.to_string()))?;
    if crate::batch_profile::enabled() {
        let [gas_us, infos_us, copy_us] = took_us;
        tracing::info!(target: "n42::payload", gas_us, infos_us, copy_us, hashes_us = at.elapsed().as_micros() as u64,
            "N42_COMMIT_PROFILE: late commit stages");
    }
    Ok((LateReceipts { executed, types, cumulative }, committed, fees, hashes))
}

/// [`commit_detached_late`], its infos gathered side by side or not.
pub fn commit_detached_late_as<E, C, F>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<Executed<C>>,
    info: F,
    parallel_infos: bool,
) -> Result<(LateReceipts<C>, Committed, alloy_primitives::U256, Vec<B256>), Refused>
where
    E: BlockExecutor,
    C: ConfigureEvm,
    evm2::TxResult<TypesOf<C>>: Send + Sync,
    F: Fn(usize, u64) -> Result<(B256, N42TxType, alloy_primitives::U256), Refused> + Sync,
{
    use rayon::prelude::*;
    if parallel_infos {
        let parts = late_parts(&executed, 0, info)?;
        return commit_late_parts(executor, executed, parts);
    }
    let micros = |at: std::time::Instant| at.elapsed().as_micros() as u64;
    let at = std::time::Instant::now();
    let (committed, cumulative) = gas_of(&executed);
    let gas_us = micros(at);
    let at = std::time::Instant::now();
    let infos: Vec<(B256, N42TxType, alloy_primitives::U256)> = build_pool().install(|| {
        executed
            .par_iter()
            .with_min_len(2048)
            .map(|executed| info(executed.index, executed.result.tx_gas_used()))
            .collect::<Result<Vec<_>, Refused>>()
    })?;
    let infos_us = micros(at);
    let at = std::time::Instant::now();
    let hashes: Vec<B256> = infos.iter().map(|(hash, _, _)| *hash).collect();
    executor
        .commit_detached_hashes(hashes.iter().copied())
        .map_err(|err| Refused::Commit(err.to_string()))?;
    let hashes_us = micros(at);
    let at = std::time::Instant::now();
    let fees = infos.iter().fold(alloy_primitives::U256::ZERO, |fees, (_, _, fee)| fees + *fee);
    let types = infos.into_iter().map(|(_, tx_type, _)| tx_type).collect();
    if crate::batch_profile::enabled() {
        tracing::info!(target: "n42::payload", gas_us, infos_us, hashes_us, fees_us = micros(at),
            "N42_COMMIT_PROFILE: late commit stages");
    }
    Ok((LateReceipts { executed, types, cumulative }, committed, fees, hashes))
}

/// [`commit_detached`] with the receipts made on a thread of their own: the
/// state does not depend on them, so the caller derives the block's state
/// root while they are made and joins them before it needs them.
pub fn commit_detached_deferred<E, T>(
    executor: &mut TrackingExecutor<E>,
    executed: Vec<(B256, N42TxType, evm2::TxResult<T>)>,
) -> Result<(std::thread::JoinHandle<Vec<Receipt>>, Committed), Refused>
where
    E: BlockExecutor,
    T: evm2::EvmTypes + 'static,
    evm2::TxResult<T>: Send + 'static,
{
    use rayon::prelude::*;
    use reth_evm::{ReceiptBuilder as _, ReceiptBuilderCtx};
    let mut committed = Committed::default();
    let mut cumulative = Vec::with_capacity(executed.len());
    for (_, _, result) in &executed {
        committed.gas_used += result.tx_gas_used();
        committed.regular_gas_used += result.execution_gas_spent();
        committed.state_gas_used += result.state_gas_spent();
        cumulative.push(committed.gas_used);
    }
    executor
        .commit_detached_hashes(executed.iter().map(|(hash, _, _)| *hash))
        .map_err(|err| Refused::Commit(err.to_string()))?;
    let receipts = std::thread::Builder::new()
        .name("detached-receipts".into())
        .spawn(move || {
            crate::parallel_common::build_pool().install(|| {
                executed
                    .into_par_iter()
                    .with_min_len(2048)
                    .zip(cumulative)
                    .map(|((_, tx_type, result), cumulative_gas_used)| {
                        crate::evm_config::N42ReceiptBuilder.build_receipt::<T>(ReceiptBuilderCtx {
                            tx_type,
                            result,
                            cumulative_gas_used,
                        })
                    })
                    .collect()
            })
        })
        .map_err(|err| Refused::Commit(err.to_string()))?;
    Ok((receipts, committed))
}

/// A batch's changes: checked, for the merge, or also split by shard.
enum BatchBundle {
    Checked(crate::graft_fold::CheckedBundle),
    Part(crate::sharded_output::ShardPart),
}

/// What one batch hands back: its place among the batches, the candidates
/// it skipped, its bundle, the accounts it touched and left unchanged, and
/// its times (open, run, bundle, whole; microseconds) with the direct path's
/// counts.
type BatchOut =
    Result<(usize, Vec<usize>, BatchBundle, Vec<(Address, AccountInfo)>, [u64; 4], (u64, u64)), Refused>;

/// [`execute_batches`] with the batches' changes kept apart and indexed by
/// shard ([`crate::sharded_output`]) instead of merged into one map: the run's
/// `sharded` holds them and its `merged` is empty.
pub fn execute_batches_sharded<C, D>(
    config: &C,
    env: &EvmEnvFor<C>,
    keys: &[(Address, Address)],
    convert: &(dyn Fn(usize) -> Recovered<EvmTxOf<C>> + Sync),
    open: &(dyn Fn() -> Option<D> + Sync),
    direct: Option<&DirectTransfers<EvmTxOf<C>>>,
) -> Result<ParallelRun<C>, Refused>
where
    C: ConfigureEvm + Sync,
    EvmEnvFor<C>: Sync,
    D: evm2::evm::Database + Send + 'static,
    evm2::TxResult<TypesOf<C>>: Send + Sync + Default,
    EvmTxOf<C>: alloy_consensus::Transaction,
{
    run_batches(config, env, keys, convert, open, direct, true)
}

/// Runs the candidates' transfers in batches on the build pool, each batch on
/// an EVM from `config` with `env` over a database `open` returns (a view of
/// the block's parent). `keys` are the candidates' (sender, recipient);
/// `convert` gives candidate `i` as the EVM executes it, on the batch's
/// thread.
///
/// `direct`, when given, applies each batch's plain transfers straight to
/// the batch's accounts ([`crate::direct_transfer`]); the first transaction
/// of a batch it does not apply goes to an EVM made then over the same
/// accounts, and the rest of that batch runs on it.
///
/// `Err` when the candidates are not all transfers away from the
/// beneficiary, a view of the parent cannot be opened, or the batches made a
/// change the merge does not model: nothing of the run is kept, and the
/// serial path takes every candidate.
pub fn execute_batches<C, D>(
    config: &C,
    env: &EvmEnvFor<C>,
    keys: &[(Address, Address)],
    convert: &(dyn Fn(usize) -> Recovered<EvmTxOf<C>> + Sync),
    open: &(dyn Fn() -> Option<D> + Sync),
    direct: Option<&DirectTransfers<EvmTxOf<C>>>,
) -> Result<ParallelRun<C>, Refused>
where
    C: ConfigureEvm + Sync,
    EvmEnvFor<C>: Sync,
    D: evm2::evm::Database + Send + 'static,
    evm2::TxResult<TypesOf<C>>: Send + Sync + Default,
    EvmTxOf<C>: alloy_consensus::Transaction,
{
    run_batches(config, env, keys, convert, open, direct, false)
}

fn run_batches<C, D>(
    config: &C,
    env: &EvmEnvFor<C>,
    keys: &[(Address, Address)],
    convert: &(dyn Fn(usize) -> Recovered<EvmTxOf<C>> + Sync),
    open: &(dyn Fn() -> Option<D> + Sync),
    direct: Option<&DirectTransfers<EvmTxOf<C>>>,
    sharded: bool,
) -> Result<ParallelRun<C>, Refused>
where
    C: ConfigureEvm + Sync,
    EvmEnvFor<C>: Sync,
    D: evm2::evm::Database + Send + 'static,
    evm2::TxResult<TypesOf<C>>: Send + Sync + Default,
    EvmTxOf<C>: alloy_consensus::Transaction,
{
    use evm2::EvmFeatures;
    let entered = std::time::Instant::now();
    let beneficiary = env.block_env().beneficiary;
    // Taken before anything can return, so it never reaches a later run.
    let pre_partition = crate::parallel_common::take_pre_partition(keys.len(), beneficiary);
    let version = env.version();
    if version.feature(EvmFeatures::EIP2780) || version.feature(EvmFeatures::EIP8037) {
        return Err(Refused::Fork);
    }
    let mut phases = Phases::default();
    let at = std::time::Instant::now();
    let groups = match pre_partition {
        Some(groups) => groups,
        None => partition_by_sender(keys, beneficiary).map_err(Refused::NotParallel)?,
    };
    phases.groups = groups.len();
    // Batches of whole groups, about equal in transfers: a couple of
    // thousand transfers each, at most two per worker. Each batch opens its
    // own view of the parent, which is not free.
    let pool = crate::parallel_common::run_pool();
    let workers = pool.current_num_threads().max(1);
    let batches = batch_groups(&groups, keys.len(), workers);
    phases.batches = batches.len();
    phases.partition_ms = at.elapsed().as_millis() as u64;

    let at = std::time::Instant::now();
    // Each result goes into its candidate's slot from the batch's own
    // thread: collecting the batches' vectors and sorting them by index was
    // 80-150 ms of a full block's build (loop138-139).
    let slots: Vec<std::sync::OnceLock<Executed<C>>> = (0..keys.len()).map(|_| std::sync::OnceLock::new()).collect();
    let micros = |at: std::time::Instant| at.elapsed().as_micros() as u64;
    let run_batch = |id: usize, members: &Vec<&Vec<usize>>| -> BatchOut {
        let batch_at = std::time::Instant::now();
        // The parent's state: the direct path reads through it into the
        // batch state, and the batch's EVM, when one is made, reads it under
        // the accounts the direct path changed (`Layered::over`).
        let mut parent = Some(open().ok_or(Refused::NotParallel(NotParallel::NoState))?);
        let open_us = micros(batch_at);
        crate::batch_profile::reset_thread();
        let mut sums = crate::batch_profile::BatchSums::default();
        use crate::batch_profile::Segment;
        let run_at = std::time::Instant::now();
        let txs = members.iter().map(|g| g.len()).sum::<usize>();
        let (mut direct_hits, mut delegated) = (0u64, 0u64);
        // The batch's EVM, made at the first transaction the direct path
        // does not apply (at the start without it).
        let mut evm = None;
        let mut state = BatchState::with_capacity(txs * 2 + 1);
        let mut skipped = Vec::new();
        // Senders with a refused transfer: their later ones would only fail
        // their nonce check, and are skipped unrun.
        let mut refused = alloy_primitives::map::AddressHashSet::default();
        let put = |i: usize, result| {
            slots[i]
                .set(Executed { index: i, result })
                .map_err(|_| Refused::NotParallel(NotParallel::Failed(i, "executed twice".to_owned())))
        };
        for group in members {
            for &i in group.iter() {
                let (sender, to) = keys[i];
                if !refused.is_empty() && refused.contains(&sender) {
                    skipped.push(i);
                    continue;
                }
                // Converted here, on the batch's thread: the conversion of a
                // full block was 55-100 ms of the builder's own thread
                // otherwise.
                let at = sums.start();
                let tx = convert(i);
                sums.end(Segment::Convert, at);
                if tx.signer() != sender || alloy_consensus::Transaction::to(tx.inner()) != Some(to) {
                    return Err(Refused::NotParallel(NotParallel::Failed(
                        i,
                        "candidate identity changed during conversion".to_owned(),
                    )));
                }
                let at = sums.start();
                let shape = direct.zip(parent.as_ref()).and_then(|(direct, _)| direct.shape(&tx));
                sums.end(Segment::Shape, at);
                if let (Some(direct), Some(parent), Some(shape)) = (direct, parent.as_mut(), shape.as_ref()) {
                    let at = sums.start();
                    let step = direct.apply(shape, parent, &mut state, |_| true);
                    sums.end(Segment::Apply, at);
                    if let Step::Applied { state_gas } = step {
                        direct_hits += 1;
                        let at = sums.start();
                        put(i, direct.result_for(shape, state_gas))?;
                        sums.end(Segment::Result, at);
                        continue;
                    }
                }
                let evm_at = sums.start();
                if direct.is_some() {
                    delegated += 1;
                }
                let evm = match &mut evm {
                    Some(evm) => evm,
                    None => {
                        let Some(parent) = parent.take() else {
                            return Err(Refused::NotParallel(NotParallel::NoState));
                        };
                        evm.insert(config.evm_with_env(Layered::over(parent, &state), env.clone()))
                    }
                };
                match evm.transact(&tx) {
                    // One that used more than a transfer's gas ran code, and
                    // code may read what another batch changes: not the
                    // batches'. Checked before the commit: a transfer
                    // refused here leaves the batch's state as it was.
                    Ok(out) if out.result.tx_gas_used() == TRANSFER_GAS => {
                        state.commit(&out.pending_state).map_err(Refused::Unsupported)?;
                        evm.commit_state(&out.pending_state);
                        put(i, out.result)?;
                    }
                    Ok(_) | Err(_) => {
                        skipped.push(i);
                        refused.insert(sender);
                    }
                }
                sums.end(Segment::Evm, evm_at);
            }
        }
        sums.finish();
        crate::direct_transfer::count(direct_hits, delegated);
        let run_us = micros(run_at);
        let merge_at = std::time::Instant::now();
        // Checked here, on the batch's thread: the merge only enters it.
        let bundle = crate::graft_fold::CheckedBundle::new(state.take_bundle()).map_err(Refused::Fold)?;
        let bundle = if sharded {
            BatchBundle::Part(crate::sharded_output::ShardPart::new(bundle))
        } else {
            BatchBundle::Checked(bundle)
        };
        let touched = state.take_touched();
        Ok((id, skipped, bundle, touched, [open_us, run_us, micros(merge_at), micros(batch_at)], (direct_hits, delegated)))
    };
    // Each batch's bundle is merged here as the batch finishes, beside the
    // batches still running: a full block's merge after the last of them was
    // 45 ms of this thread with the pool idle.
    let (mut skipped, mut touched) = (Vec::new(), Vec::new());
    let (mut open_us, mut run_us, mut merge_us, mut fold_us) = (0u64, 0u64, 0u64, 0u64);
    // Room for every sender and recipient, and for the block's own accounts
    // the fold enters afterwards.
    let capacity = keys.len() * 2 + 64;
    let mut merger = match (sharded, merge_map::take(capacity)) {
        (true, _) => crate::graft_fold::BatchMerger::default(),
        (false, Some(state)) => crate::graft_fold::BatchMerger::with_state(state),
        (false, None) => crate::graft_fold::BatchMerger::with_capacity(capacity),
    };
    let mut parts: Vec<Option<crate::sharded_output::ShardPart>> = (0..batches.len()).map(|_| None).collect();
    let mut failed = None;
    let (send, results) = std::sync::mpsc::channel::<BatchOut>();
    pool.in_place_scope(|scope| {
        for (id, members) in batches.iter().enumerate() {
            let (send, run_batch) = (send.clone(), &run_batch);
            scope.spawn(move |_| {
                // The receiver outlives the scope.
                let _ = send.send(run_batch(id, members));
            });
        }
        drop(send);
        for result in results {
            if failed.is_some() {
                continue;
            }
            match result {
                Ok((id, s, bundle, t, [open, run, merge, whole], (hits, delegated))) => {
                    skipped.extend(s);
                    touched.extend(t);
                    open_us += open;
                    run_us += run;
                    merge_us += merge;
                    phases.batch_ms_max = phases.batch_ms_max.max(whole / 1000);
                    phases.direct_hits += hits;
                    phases.direct_delegated += delegated;
                    let fold_at = std::time::Instant::now();
                    match bundle {
                        BatchBundle::Checked(bundle) => {
                            if let Err(refused) = merger.add(bundle) {
                                failed = Some(Refused::Fold(refused));
                            }
                        }
                        BatchBundle::Part(part) => parts[id] = Some(part),
                    }
                    fold_us += micros(fold_at);
                }
                Err(refused) => failed = Some(refused),
            }
        }
    });
    phases.groups_ms = at.elapsed().as_millis() as u64;
    if let Some(refused) = failed {
        return Err(refused);
    }

    let at = std::time::Instant::now();
    phases.open_ms_sum = open_us / 1000;
    phases.run_ms_sum = run_us / 1000;
    phases.batch_merge_ms_sum = merge_us / 1000;
    let (merged, sharded) = if sharded {
        // The shards' index, one task per shard on the pool the batches
        // have left; the batches in their order.
        let parts: Vec<_> = parts.into_iter().flatten().collect();
        if parts.len() != batches.len() {
            return Err(Refused::NotParallel(NotParallel::Failed(0, "a batch's part is missing".to_owned())));
        }
        let sharded = pool.install(|| crate::sharded_output::ShardedOutput::build(parts)).map_err(Refused::Fold)?;
        (MergedBatches::default(), Some(sharded))
    } else {
        // The reverts' one sorted set, on the pool the batches have left.
        let merged = pool.install(|| merger.finish());
        // The next block's map is made while this one's output is used.
        merge_map::prepare(capacity);
        (merged, None)
    };
    phases.merge_ms = (fold_us + micros(at)) / 1000;
    // Candidate order, as the serial builder would have laid the block out
    // (each sender's transfers were run in that order, and the merge does
    // not care): the slots are in that order already.
    let executed: Vec<Executed<C>> = slots.into_iter().filter_map(|slot| slot.into_inner()).collect();
    skipped.sort_unstable();
    phases.collect_ms = at.elapsed().as_millis() as u64;
    if crate::batch_profile::enabled() {
        let (sums, parent_reads) = crate::batch_profile::take_run();
        tracing::info!(
            target: "n42::payload",
            transfers = keys.len(),
            batches = batches.len(),
            parent_reads,
            ?sums,
            run_ms_sum = phases.run_ms_sum,
            batch_merge_ms_sum = phases.batch_merge_ms_sum,
            "N42_BATCH_PROFILE: batch time by segment (thread ms)"
        );
    }
    phases.inner_ms = entered.elapsed().as_millis() as u64;
    Ok(ParallelRun { executed, skipped, merged, sharded, touched, phases })
}

/// `N42_MERGE_PREFAULT=1`: the batches' merge enters a block's accounts into
/// a table made, and its pages written, on a background thread after the
/// previous block's merge, instead of into a fresh table whose pages fault
/// in on the builder thread as the merge fills them. The table is the size
/// a fresh one would be and the merge's output is the same; a block of
/// another size gets a fresh table.
pub mod merge_map {
    use crate::graft_fold::prefaulted_state;
    use alloy_primitives::map::AddressMap;
    use evm2::block::bundle_state::BundleAccount;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
    use std::sync::Mutex;

    /// 0: from the environment; 1: off; 2: on.
    static SWITCH: AtomicU8 = AtomicU8::new(0);
    static READY: Mutex<Option<(usize, AddressMap<BundleAccount>)>> = Mutex::new(None);
    static MAKING: AtomicBool = AtomicBool::new(false);
    static HITS: AtomicU64 = AtomicU64::new(0);
    static MISSES: AtomicU64 = AtomicU64::new(0);

    /// Whether the merge takes a prefaulted table.
    pub fn enabled() -> bool {
        match SWITCH.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let on = std::env::var("N42_MERGE_PREFAULT").is_ok_and(|v| v == "1");
                SWITCH.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                on
            }
        }
    }

    /// Overrides the environment, for a comparison in one process.
    pub fn set_enabled(on: bool) {
        SWITCH.store(if on { 2 } else { 1 }, Ordering::Relaxed);
        if !on {
            *READY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Merges that took a prefaulted table, and those that made a fresh one.
    pub fn counts() -> (u64, u64) {
        (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
    }

    /// Whether a table is ready.
    pub fn ready() -> bool {
        READY.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// The prefaulted table for `accounts`, if one of that size is ready.
    pub(crate) fn take(accounts: usize) -> Option<AddressMap<BundleAccount>> {
        if !enabled() {
            return None;
        }
        let taken = READY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|(made_for, _)| *made_for == accounts)
            .map(|(_, state)| state);
        let (counter, outcome) = match taken {
            Some(_) => (&HITS, "hit"),
            None => (&MISSES, "miss"),
        };
        counter.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("n42_merge_prefault_total", "outcome" => outcome).increment(1);
        taken
    }

    /// Makes the table for a next merge of `accounts` on a background
    /// thread, unless one is being made.
    pub(crate) fn prepare(accounts: usize) {
        if !enabled() || MAKING.swap(true, Ordering::AcqRel) {
            return;
        }
        if READY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(made_for, _)| *made_for == accounts)
        {
            MAKING.store(false, Ordering::Release);
            return;
        }
        let made = std::thread::Builder::new().name("merge-prefault".into()).spawn(move || {
            let started = std::time::Instant::now();
            let state = prefaulted_state(accounts);
            metrics::histogram!("n42_merge_prefault_ms").record(started.elapsed().as_secs_f64() * 1000.0);
            *READY.lock().unwrap_or_else(|e| e.into_inner()) = Some((accounts, state));
            MAKING.store(false, Ordering::Release);
        });
        if made.is_err() {
            MAKING.store(false, Ordering::Release);
        }
    }
}

static IMPORTS_PARALLEL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IMPORTS_REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Imports that went parallel, since start.
pub fn imports_parallel() -> u64 {
    IMPORTS_PARALLEL.load(std::sync::atomic::Ordering::Relaxed)
}

/// Imports the parallel step refused (each then imported serially by the
/// caller), since start.
pub fn imports_refused() -> u64 {
    IMPORTS_REFUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// What a parallel import did, for its log line.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportStats {
    /// Transfers executed in batches (the block's leading plain transfers).
    pub txs: usize,
    /// Transactions executed after them by the block's executor.
    pub tail: usize,
    /// Accounts the batches changed.
    pub accounts: usize,
    /// Of those, written into the executor's overlay (the withdrawal
    /// recipients among them; every one when a tail follows).
    pub cached: usize,
    /// The batches' phases.
    pub phases: Phases,
    /// The executor's part (pre-execution, receipts, the block's end and
    /// the fold), microseconds.
    pub finish_us: u64,
    /// Whether a run made ahead was adopted in place of the batches, and if
    /// not, why. `None` when none was offered.
    pub ahead: Option<Result<(), crate::ahead::Rejected>>,
    /// The key the block's restored slots were filed under.
    pub restored_key: Option<B256>,
}

/// An import's batches made before the block arrived, on its parent's filed
/// accounts (`N42_IMPORT_AHEAD=1`), with what they ran under.
#[derive(Debug)]
pub struct ImportRun {
    run: ParallelRun<N42EvmConfig>,
    direct: DirectTransfers<EvmTxOf<N42EvmConfig>>,
    candidates: usize,
    strayed: bool,
}

impl ImportRun {
    /// The run, if it is the one a block with `candidates` candidates and
    /// the direct path `direct` would make. The caller has checked that the
    /// block's transactions are the run's and that its parent is the block
    /// whose accounts the run read, imported with that very output.
    fn adopt(
        self,
        candidates: usize,
        direct: Option<&DirectTransfers<EvmTxOf<N42EvmConfig>>>,
    ) -> Result<ParallelRun<N42EvmConfig>, crate::ahead::Rejected> {
        use crate::ahead::Rejected;
        if self.strayed {
            return Err(Rejected::Strayed);
        }
        if self.candidates != candidates {
            return Err(Rejected::Candidates);
        }
        if !direct.is_some_and(|direct| self.direct.same_as(direct)) {
            return Err(Rejected::Environment);
        }
        crate::ahead::check_direct(&self.run, candidates)?;
        Ok(self.run)
    }
}

/// Runs the batches of a block that has not arrived: `transactions` under
/// `env`, the environment it is expected to have, over what `open` gives (its
/// parent's filed accounts, [`crate::ahead::OverFiled`], noting stray reads in
/// `strayed`). Nothing is kept anywhere: dropping the run leaves no trace.
pub fn run_import_ahead<D>(
    config: &N42EvmConfig,
    env: &EvmEnvFor<N42EvmConfig>,
    transactions: &[N42TxEnvelope],
    senders: &[Address],
    open: &(dyn Fn() -> Option<D> + Sync),
    strayed: &std::sync::atomic::AtomicBool,
) -> Result<ImportRun, Refused>
where
    D: evm2::evm::Database + Send + 'static,
{
    if !crate::fast_transfer::covers(env.spec) || transactions.len() != senders.len() {
        return Err(Refused::Fork);
    }
    let keys = import_keys(transactions, senders, env.block.beneficiary);
    let direct =
        DirectTransfers::for_env(env, crate::direct_transfer::shape_of).ok_or(Refused::Fork)?;
    if keys.is_empty() {
        return Err(Refused::NotParallel(NotParallel::NotATransfer(0)));
    }
    let convert = |i: usize| {
        Recovered::new_unchecked(
            n42_tx_types::execution::evm_tx_of(&transactions[i]),
            senders[i],
        )
    };
    let run = execute_batches(
        &batch_config(config),
        env,
        &keys,
        &convert,
        open,
        Some(&direct),
    )?;
    Ok(ImportRun {
        run,
        direct,
        candidates: keys.len(),
        strayed: strayed.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// The (sender, recipient) of a block's leading transactions the batches
/// take: up to the first that is not a plain transfer or names the
/// beneficiary.
fn import_keys(
    transactions: &[N42TxEnvelope],
    senders: &[Address],
    beneficiary: Address,
) -> Vec<(Address, Address)> {
    transactions
        .iter()
        .zip(senders)
        .map_while(|(tx, sender)| {
            import_key(tx, *sender).filter(|(from, to)| *from != beneficiary && *to != beneficiary)
        })
        .collect()
}

/// A transaction's (sender, recipient) when the batches take it: a call
/// with no input, no access list, no blobs and no authorizations.
fn import_key(tx: &N42TxEnvelope, sender: Address) -> Option<(Address, Address)> {
    use alloy_consensus::Transaction as _;
    (tx.input().is_empty()
        && tx.access_list().is_none_or(|list| list.is_empty())
        && tx.blob_versioned_hashes().is_none()
        && tx.authorization_list().is_none())
    .then(|| tx.to())
    .flatten()
    .filter(|to| *to != sender)
    .map(|to| (sender, to))
}

/// The parallel import of a sealed block: its leading plain transfers --
/// every transaction up to the first that is not one or that names the
/// beneficiary -- executed in sender batches over the parent
/// ([`execute_batches`], `open` yields one view of the parent per batch),
/// then the block's own executor over `main_db` (the same parent): its
/// pre-execution changes, the transfers' receipts with the cache half, the
/// rest of the block transaction by transaction, the block's end and the
/// fold. A block of transfers only installs just the withdrawal recipients
/// in the executor's cache ([`CacheScope::Only`]); a block with a serial
/// tail installs every batch account, which the tail may read.
///
/// `Err` names why the block is not imported this way, with nothing of it
/// kept: the caller imports it serially, and a block that is genuinely
/// invalid is refused there with the stock executor's error. Signature
/// recovery and every consensus check stay with the caller.
pub fn import_block<M, D>(
    config: &N42EvmConfig,
    block: &RecoveredBlock<Block>,
    main_db: M,
    open: &(dyn Fn() -> Option<D> + Sync),
) -> Result<(BlockExecutionOutput<Receipt>, ImportStats), Refused>
where
    M: evm2::evm::Database,
    D: evm2::evm::Database + Send + 'static,
{
    if block.header().block_access_list_hash.is_some() {
        return Err(refuse(Refused::Fork));
    }
    let env = config.evm_env(block.header()).map_err(|err| refuse(Refused::Commit(err.to_string())))?;
    let ctx = config
        .context_for_block(block.sealed_block())
        .map_err(|err| refuse(Refused::Commit(err.to_string())))?;
    import_transactions(
        config,
        env,
        ctx,
        &block.body().transactions,
        block.senders(),
        main_db,
        open,
        None,
    )
}

/// [`import_block`] for a block as the engine API carries it, with `senders`
/// recovered by the caller: the environment and the context are the ones the
/// engine executes the payload with.
pub fn import_payload<M, D>(
    config: &N42EvmConfig,
    payload: &alloy_rpc_types_engine::ExecutionData,
    transactions: &[N42TxEnvelope],
    senders: &[Address],
    main_db: M,
    open: &(dyn Fn() -> Option<D> + Sync),
) -> Result<(BlockExecutionOutput<Receipt>, ImportStats), Refused>
where
    M: evm2::evm::Database,
    D: evm2::evm::Database + Send + 'static,
{
    import_payload_with(config, payload, transactions, senders, main_db, open, None)
}

/// [`import_payload`] with the batches `made` ahead for exactly these
/// `transactions` on the output the payload's parent was imported with. They
/// stand in for the block's own batches when [`ImportRun::adopt`] takes them;
/// otherwise the batches run as without them.
pub fn import_payload_with<M, D>(
    config: &N42EvmConfig,
    payload: &alloy_rpc_types_engine::ExecutionData,
    transactions: &[N42TxEnvelope],
    senders: &[Address],
    main_db: M,
    open: &(dyn Fn() -> Option<D> + Sync),
    made: Option<ImportRun>,
) -> Result<(BlockExecutionOutput<Receipt>, ImportStats), Refused>
where
    M: evm2::evm::Database,
    D: evm2::evm::Database + Send + 'static,
{
    use reth_evm::ConfigureEngineEvm as _;
    if payload.payload.block_access_list().is_some() || transactions.len() != senders.len() {
        return Err(refuse(Refused::Fork));
    }
    let env = config.evm_env_for_payload(payload).map_err(|err| refuse(Refused::Commit(err.to_string())))?;
    let ctx = config.context_for_payload(payload).map_err(|err| refuse(Refused::Commit(err.to_string())))?;
    import_transactions(config, env, ctx, transactions, senders, main_db, open, made)
}

fn refuse(why: Refused) -> Refused {
    IMPORTS_REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    why
}

#[expect(clippy::too_many_arguments)]
fn import_transactions<M, D>(
    config: &N42EvmConfig,
    env: EvmEnvFor<N42EvmConfig>,
    ctx: reth_evm::ExecutionCtxFor<'_, N42EvmConfig>,
    transactions: &[N42TxEnvelope],
    senders: &[Address],
    main_db: M,
    open: &(dyn Fn() -> Option<D> + Sync),
    made: Option<ImportRun>,
) -> Result<(BlockExecutionOutput<Receipt>, ImportStats), Refused>
where
    M: evm2::evm::Database,
    D: evm2::evm::Database + Send + 'static,
{
    let refused = refuse;
    let commit_err = |err: &dyn std::fmt::Display| Refused::Commit(err.to_string());
    if !crate::fast_transfer::covers(env.spec) {
        return Err(refused(Refused::Fork));
    }
    let beneficiary = env.block.beneficiary;
    let keys = import_keys(transactions, senders, beneficiary);
    if keys.is_empty() {
        return Err(refused(Refused::NotParallel(NotParallel::NotATransfer(0))));
    }
    let tail = keys.len()..transactions.len();
    let tail_len = tail.len();
    let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(&transactions[i]), senders[i]);
    let direct = DirectTransfers::for_env(&env, crate::direct_transfer::shape_of);
    let made = made.map(|made| made.adopt(keys.len(), direct.as_ref()));
    let ahead = made
        .as_ref()
        .map(|made| made.as_ref().map(|_| ()).map_err(|why| *why));
    let run = match made {
        Some(Ok(run)) => run,
        _ => execute_batches(
            &batch_config(config),
            &env,
            &keys,
            &convert,
            open,
            direct.as_ref(),
        )
        .map_err(refused)?,
    };
    if let Some(&i) = run.skipped.first() {
        return Err(refused(Refused::NotParallel(NotParallel::Failed(
            i,
            "refused by the EVM on the batches' view".to_owned(),
        ))));
    }
    // The stock import's inclusion check, which the receipts' commit skips:
    // a block whose transaction does not fit the remaining gas is the stock
    // import's to refuse.
    InclusionGas::of(&env.version, env.block.gas_limit.saturating_to::<u64>())
        .check(run.executed.iter().map(|e| {
            let used = BlockGasUsed {
                cumulative: e.result.tx_gas_used(),
                regular: e.result.execution_gas_spent(),
                state: e.result.state_gas_spent(),
            };
            (e.index, alloy_consensus::Transaction::gas_limit(&transactions[e.index]), used)
        }))
        .map_err(|i| refused(Refused::InclusionGas(i)))?;
    let finish_at = std::time::Instant::now();
    let ParallelRun { executed, merged, touched, phases, .. } = run;
    let accounts = merged.len();
    let withdrawals: Vec<Address> =
        ctx.withdrawals.as_deref().map_or_else(Vec::new, |w| w.iter().map(|w| w.address).collect());
    let (scope, cached) = if tail.is_empty() {
        (CacheScope::Only(&withdrawals), withdrawals.iter().filter(|a| merged.get(a).is_some()).count())
    } else {
        (CacheScope::All, accounts)
    };
    let evm = config.evm_with_env(main_db, env);
    let mut executor = config.block_executor_factory().create_executor(evm, ctx);
    executor.apply_pre_execution_changes().map_err(|err| refused(commit_err(&err)))?;
    let txs = executed.len();
    let results = executed.into_iter().map(|e| {
        let tx = &transactions[e.index];
        (*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), e.result)
    });
    commit_run(&mut executor, results, merged, touched, scope).map_err(refused)?;
    for i in tail {
        executor
            .execute_transaction(Recovered::new_unchecked(&transactions[i], senders[i]))
            .map_err(|err| refused(commit_err(&err)))?;
    }
    let output = executor.finish().map_err(|err| match &err {
        reth_evm::BlockExecutionError::Internal(internal) => match internal.downcast_other::<FoldRefused>() {
            Some(fold) => refused(Refused::Fold(*fold)),
            None => refused(commit_err(&err)),
        },
        _ => refused(commit_err(&err)),
    })?;
    IMPORTS_PARALLEL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stats = ImportStats {
        txs,
        tail: tail_len,
        accounts,
        cached,
        phases,
        finish_us: finish_at.elapsed().as_micros() as u64,
        ahead,
        restored_key: crate::restored_slots::take_last_key(),
    };
    Ok((output, stats))
}

/// `N42_BATCH_FAST_TRANSFER` (default on; `0` runs the batches' EVM
/// transactions through the stock handlers).
pub fn batch_fast_transfer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_BATCH_FAST_TRANSFER").map_or(true, |v| v != "0"))
}

/// The configuration the batches' EVMs are made from: `config`'s chain with
/// the transfer fast path ([`crate::fast_transfer`]) as
/// [`batch_fast_transfer`] says, whatever `config` itself runs with.
pub fn batch_config(config: &N42EvmConfig) -> N42EvmConfig {
    N42EvmConfig::with_evm_factory(
        config.chain_spec().clone(),
        crate::N42EvmFactory::with_fast_transfers(batch_fast_transfer()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        parallel_tests::{config, config_on, CHAIN_ID},
        restored_slots_env_key, restored_slots_execution_key, restored_slots_for, restored_slots_key,
    };
    use alloy_consensus::{BlockBody, Header, TxEip1559, TxEip2930, TxLegacy};
    use alloy_eips::{eip2935, eip4788, eip4895::Withdrawal, eip7002, eip7251};
    use alloy_primitives::{keccak256, Bytes, Signature, TxKind, U256};
    use evm2::{
        bytecode::Bytecode,
        evm::{CacheDB, EmptyDB},
    };
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use reth_evm::execute::{BasicBlockExecutor, Executor as _};

    type Output = BlockExecutionOutput<Receipt>;
    type Tx = Recovered<N42TxEnvelope>;

    /// Clear of the precompiles (0x01-0x11): a value transfer to one of
    /// those runs out of gas at 21,000 and moves nothing.
    fn addr(i: u64) -> Address {
        Address::left_padding_from(&(0x1_0000 + i).to_be_bytes())
    }

    const BENEFICIARY: u64 = 0xbe;
    /// A contract that stores its calldata's first word at slot 0.
    const STORE: u64 = 0x5701;
    const FRESH: u64 = 0xf00d;
    const FUND: u64 = 1_000_000_000_000_000_000;
    /// Enough for two transfers of 1,000 at a fee cap of 100 and not a
    /// third (each settles at 10 a gas).
    const TWO_TRANSFERS: u64 = 2_312_000;
    const POOR: u64 = 30;
    const DELEGATED: u64 = 31;

    fn code(db: &mut CacheDB<EmptyDB>, address: Address, bytes: Bytes, balance: u64) {
        let hash = keccak256(&bytes);
        db.insert_account_info(&address, AccountInfo::new(U256::from(balance), 1, hash, Some(Bytecode::new_raw(bytes))));
    }

    fn parent() -> CacheDB<EmptyDB> {
        let mut db = CacheDB::new(EmptyDB::default());
        for i in 1..=40 {
            db.insert_account_info(&addr(i), AccountInfo::empty().with_balance(U256::from(FUND)));
        }
        db.insert_account_info(&addr(BENEFICIARY), AccountInfo::empty().with_balance(U256::from(1u64)));
        db.insert_account_info(&addr(POOR), AccountInfo::empty().with_balance(U256::from(TWO_TRANSFERS)));
        // PUSH1 0 CALLDATALOAD PUSH1 0 SSTORE STOP
        code(&mut db, addr(STORE), Bytes::from_static(&[0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x00]), 0);
        let mut delegation = vec![0xef, 0x01, 0x00];
        delegation.extend_from_slice(addr(2).as_slice());
        code(&mut db, addr(DELEGATED), delegation.into(), FUND);
        for (address, bytes) in [
            (eip4788::BEACON_ROOTS_ADDRESS, eip4788::BEACON_ROOTS_CODE.clone()),
            (eip2935::HISTORY_STORAGE_ADDRESS, eip2935::HISTORY_STORAGE_CODE.clone()),
            (eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_CODE.clone()),
            (eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_CODE.clone()),
        ] {
            code(&mut db, address, bytes, 1);
        }
        db
    }

    /// The senders are given with the block, so no signature is recovered.
    fn signed(tx: Transaction, from: Address) -> Tx {
        Recovered::new_unchecked(TransactionSigned::new_unhashed(tx, Signature::test_signature()).into(), from)
    }

    #[expect(clippy::too_many_arguments)]
    fn fee_call(from: u64, nonce: u64, to: TxKind, value: u64, gas_limit: u64, input: Bytes, max_fee: u128, priority: u128) -> Tx {
        signed(
            Transaction::Eip1559(TxEip1559 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: priority,
                to,
                value: U256::from(value),
                input,
                ..Default::default()
            }),
            addr(from),
        )
    }

    fn tx(from: u64, nonce: u64, to: Address, value: u64, gas_limit: u64, input: Bytes) -> Tx {
        fee_call(from, nonce, TxKind::Call(to), value, gas_limit, input, 100, 3)
    }

    fn transfer(from: u64, nonce: u64, to: Address, value: u64) -> Tx {
        tx(from, nonce, to, value, 21_000, Bytes::new())
    }

    fn fee_tx(from: u64, nonce: u64, to: Address, value: u64, max_fee: u128, priority: u128) -> Tx {
        fee_call(from, nonce, TxKind::Call(to), value, 21_000, Bytes::new(), max_fee, priority)
    }

    fn legacy_tx(from: u64, nonce: u64, to: Address, value: u64, chain_id: Option<u64>) -> Tx {
        signed(
            Transaction::Legacy(TxLegacy {
                chain_id,
                nonce,
                gas_price: 50,
                gas_limit: 21_000,
                to: TxKind::Call(to),
                value: U256::from(value),
                input: Bytes::new(),
            }),
            addr(from),
        )
    }

    fn eip2930_tx(from: u64, to: Address, value: u64, access_list: alloy_eips::eip2930::AccessList) -> Tx {
        signed(
            Transaction::Eip2930(TxEip2930 {
                chain_id: CHAIN_ID,
                nonce: 0,
                gas_price: 50,
                gas_limit: 40_000,
                to: TxKind::Call(to),
                value: U256::from(value),
                access_list,
                input: Bytes::new(),
            }),
            addr(from),
        )
    }

    fn withdrawals() -> Vec<Withdrawal> {
        vec![
            Withdrawal { index: 0, validator_index: 0, address: addr(7), amount: 1 },
            Withdrawal { index: 1, validator_index: 0, address: addr(FRESH), amount: 2 },
        ]
    }

    /// `txs` as a block of `gas_limit` with [`withdrawals`].
    fn block_with(txs: &[Tx], gas_limit: u64) -> RecoveredBlock<Block> {
        let header = Header {
            parent_hash: B256::repeat_byte(0x77),
            number: 5,
            timestamp: 1_700_000_000,
            gas_limit,
            base_fee_per_gas: Some(7),
            beneficiary: addr(BENEFICIARY),
            parent_beacon_block_root: Some(B256::repeat_byte(0x33)),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: txs.iter().map(|t| t.inner().clone()).collect(),
            ommers: Vec::new(),
            withdrawals: Some(withdrawals().into()),
        };
        RecoveredBlock::new_unhashed(Block { header, body }, txs.iter().map(|t| t.signer()).collect())
    }

    fn block_of(txs: &[Tx]) -> RecoveredBlock<Block> {
        block_with(txs, 30_000_000)
    }

    /// The batches' part of the block: plain transfers, two senders paying
    /// one recipient, one creating its recipient, one sender with two (every
    /// one pays the beneficiary its fee; a transfer to the beneficiary is
    /// not the batches', `partition_by_sender`).
    fn batch_part() -> Vec<Tx> {
        vec![
            transfer(1, 0, addr(2), 100),
            transfer(3, 0, addr(FRESH), 100_000_000_000_000_000),
            transfer(5, 0, addr(2), 300),
            transfer(6, 0, addr(7), 400),
            transfer(8, 0, addr(9), 1),
            transfer(11, 0, addr(12), 6),
            transfer(11, 1, addr(13), 7),
        ]
    }

    /// The serial part after them: spending what the batches credited, a
    /// batch sender again, the created account spending, a contract call
    /// that writes storage.
    fn serial_part() -> Vec<Tx> {
        vec![
            transfer(2, 0, addr(9), 50),
            transfer(1, 1, addr(10), 60),
            transfer(FRESH, 0, addr(11), 10),
            transfer(10, 0, addr(BENEFICIARY), 5),
            tx(4, 0, addr(STORE), 0, 100_000, Bytes::from(B256::with_last_byte(0x2a).to_vec())),
        ]
    }

    fn keys(txs: &[Tx]) -> Vec<(Address, Address)> {
        use alloy_consensus::Transaction as _;
        txs.iter().map(|t| (t.signer(), t.to().unwrap_or_default())).collect()
    }

    fn sort_reverts(out: &mut Output) {
        for reverts in out.state.reverts.iter_mut() {
            reverts.sort_unstable_by_key(|(address, _)| *address);
        }
    }

    /// Receipts, gas, requests and the whole bundle: accounts with their
    /// originals and statuses, storage, code, reverts and sizes.
    fn assert_same(ours: &Output, theirs: &Output, what: &str) {
        let (mut ours, mut theirs) = (ours.clone(), theirs.clone());
        sort_reverts(&mut ours);
        sort_reverts(&mut theirs);
        assert_eq!(ours.result, theirs.result, "{what}: receipts, gas, requests and blob gas");
        assert_eq!(ours.state, theirs.state, "{what}: the bundle, code and revert records");
    }

    fn restored_key(c: &N42EvmConfig, block: &RecoveredBlock<Block>) -> B256 {
        use alloy_consensus::transaction::TxHashRef as _;
        let env = c.evm_env(block.header()).expect("env");
        let context = restored_slots_execution_key(
            block.header().parent_hash,
            restored_slots_env_key(&env.block),
            block.header().parent_beacon_block_root,
            block.body().withdrawals.as_ref().map(|w| w.as_slice()),
            [],
        );
        restored_slots_key(context, block.body().transactions.iter().map(|tx| *tx.tx_hash()))
    }

    /// The stock import: the block through the block executor over `db`,
    /// transaction by transaction.
    fn stock_on(c: &N42EvmConfig, db: CacheDB<EmptyDB>, block: &RecoveredBlock<Block>) -> Output {
        BasicBlockExecutor::new(c.clone(), db).execute(block).expect("the stock import")
    }

    fn stock(block: &RecoveredBlock<Block>) -> Output {
        stock_on(&config(), parent(), block)
    }

    fn run_on(
        c: &N42EvmConfig,
        db: &CacheDB<EmptyDB>,
        txs: &[Tx],
        direct: bool,
    ) -> Result<ParallelRun<N42EvmConfig>, Refused> {
        let env = c.evm_env(block_of(txs).header()).expect("env");
        let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(txs[i].inner()), txs[i].signer());
        let direct = direct.then(|| {
            DirectTransfers::of_env(&env, crate::direct_transfer::shape_of).expect("the fork has the direct path")
        });
        execute_batches(c, &env, &keys(txs), &convert, &|| Some(db.clone()), direct.as_ref())
    }

    fn run_batches(txs: &[Tx]) -> Result<ParallelRun<N42EvmConfig>, Refused> {
        run_on(&config(), &parent(), txs, false)
    }

    /// `run` (of the block's first transactions) handed to the block's
    /// executor over `db`, then the rest of the block through it, finished
    /// with the fold.
    fn finish_on(
        c: &N42EvmConfig,
        db: CacheDB<EmptyDB>,
        block: &RecoveredBlock<Block>,
        run: ParallelRun<N42EvmConfig>,
        scope: CacheScope<'_>,
    ) -> Result<Output, Refused> {
        use alloy_consensus::transaction::TxHashRef as _;
        let transactions = &block.body().transactions;
        let env = c.evm_env(block.header()).expect("env");
        let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
        let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(db, env), ctx);
        ex.apply_pre_execution_changes().expect("pre");
        let batch = run.executed.len() + run.skipped.len();
        let results = run.executed.into_iter().map(|e| {
            let tx = &transactions[e.index];
            (*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), e.result)
        });
        commit_run(&mut ex, results, run.merged, run.touched, scope)?;
        for (tx, sender) in transactions.iter().zip(block.senders()).skip(batch) {
            ex.execute_transaction(Recovered::new_unchecked(tx, *sender)).expect("the transaction executes");
        }
        Ok(ex.finish().expect("the block finishes with the fold"))
    }

    /// The W2 workload's ERC-20 runtime, byte for byte
    /// (`/data/n42-build/perf/W2/runtime.hex`, 221 bytes, sha256
    /// 3d1759b5...2653d1): `balances` mapping at slot 0.
    const W2_RUNTIME: &[&str] = &[
        "346100325760043610610032575f3560e01c8063a9059cbb1461003657806370",
        "a08231146100ad576318160ddd146100d3575b5f5ffd5b506044361061003257",
        "6004358060a01c61003257602435335f525f60205260405f2080548083116100",
        "32578290039055815f5260405f2080548201808311610032579055805f528133",
        "7fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3",
        "ef60205fa360015f5260205ff35b5060243610610032576004358060a01c6100",
        "32575f525f60205260405f20545f5260205ff35b6002545f5260205ff3",
    ];
    const TOKEN: u64 = 0x4242;

    /// `balances[holder]`: keccak256(pad32(holder) ++ pad32(0)).
    fn balance_slot(holder: Address) -> U256 {
        let mut preimage = [0u8; 64];
        preimage[12..32].copy_from_slice(holder.as_slice());
        U256::from_be_bytes(keccak256(preimage).0)
    }

    /// The parent with the token deployed and holders 1 and 3 funded.
    fn with_token() -> CacheDB<EmptyDB> {
        let mut db = parent();
        let runtime = alloy_primitives::hex::decode(W2_RUNTIME.concat()).expect("hex");
        assert_eq!(runtime.len(), 221, "the W2 runtime");
        code(&mut db, addr(TOKEN), runtime.into(), 0);
        for holder in [1, 3] {
            db.insert_account_storage(&addr(TOKEN), &balance_slot(addr(holder)), &U256::from(1_000_000u64));
        }
        db
    }

    /// `transfer(to, value)` on the token, at W2's 60k gas limit.
    fn erc20_transfer(from: u64, nonce: u64, to: Address, value: u64) -> Tx {
        let mut input = vec![0xa9, 0x05, 0x9c, 0xbb];
        input.extend_from_slice(B256::left_padding_from(to.as_slice()).as_slice());
        input.extend_from_slice(&U256::from(value).to_be_bytes::<32>());
        tx(from, nonce, addr(TOKEN), 0, 60_000, input.into())
    }

    /// Contract calls are never run in a batch. Two ERC-20 transfers from
    /// two senders (two sender groups) crediting one recipient: the
    /// import's key and so the build's prefix take neither; offered to the
    /// batches anyway, neither is executed there; and a block of batched
    /// plain transfers followed by the two calls gives the receipts, gas,
    /// bundle and the recipient's token balance (1,000) of the sequential
    /// execution.
    #[test]
    fn two_erc20_credits_of_one_recipient_are_serial_and_equal_the_sequential_execution() {
        let c = config();
        let recipient = addr(0x7e57);
        let calls = vec![erc20_transfer(1, 0, recipient, 700), erc20_transfer(3, 0, recipient, 300)];
        for call in &calls {
            assert!(import_key(call.inner(), call.signer()).is_none(), "a call is not a batch candidate");
        }
        for direct in [false, true] {
            // Refused outright also means the block goes serial.
            if let Ok(run) = run_on(&c, &with_token(), &calls, direct) {
                assert!(run.executed.is_empty(), "direct {direct}: a batch executed a call");
                assert_eq!(run.skipped, vec![0, 1], "direct {direct}: both left to the serial loop");
            }
        }
        // After the batch part, where senders 1 and 3 each sent one.
        let calls = vec![erc20_transfer(1, 1, recipient, 700), erc20_transfer(3, 1, recipient, 300)];
        let batch = batch_part();
        let all: Vec<_> = batch.iter().chain(&calls).cloned().collect();
        let block = block_of(&all);
        let run = run_on(&c, &with_token(), &batch, false).expect("the batches run");
        assert!(run.skipped.is_empty(), "skipped {:?}", run.skipped);
        let ours = finish_on(&c, with_token(), &block, run, CacheScope::All).expect("the commit");
        let theirs = stock_on(&c, with_token(), &block);
        assert_same(&ours, &theirs, "batched transfers then two ERC-20 credits");
        assert!(ours.result.receipts.iter().all(|r| r.success), "every transaction succeeds");
        let token = ours.state.account(&addr(TOKEN)).expect("the token changed");
        assert_eq!(token.storage_slot(balance_slot(recipient)), Some(U256::from(1_000u64)));
    }

    /// The batches' part through [`execute_batches`] and [`commit_run`],
    /// then `serial` through the block's executor.
    fn parallel(batch: &[Tx], serial: &[Tx]) -> (Output, usize) {
        let run = run_batches(batch).expect("the batches run");
        assert!(run.skipped.is_empty(), "skipped {:?}", run.skipped);
        let batches = run.phases.batches;
        let all: Vec<_> = batch.iter().chain(serial).cloned().collect();
        (finish_on(&config(), parent(), &block_of(&all), run, CacheScope::All).expect("the commit"), batches)
    }

    /// A mixed block -- batched transfers (shared recipients, a created
    /// recipient), then a serial tail that spends what the batches credited
    /// and calls a contract that writes storage, then the withdrawals and
    /// the system contracts -- gives the receipts, gas and bundle (reverts
    /// included) the sequential execution of the same transactions gives,
    /// and files the block's restored slots under the same key.
    #[test]
    fn the_parallel_build_equals_the_sequential_execution() {
        let (batch, serial) = (batch_part(), serial_part());
        let all: Vec<_> = batch.iter().chain(&serial).cloned().collect();
        let block = block_of(&all);
        let (ours, batches) = parallel(&batch, &serial);
        assert!(restored_slots_for(restored_key(&config(), &block)).is_some(), "the batches' hashes are recorded");
        let reference = stock(&block);
        assert!(batches >= 1, "{batches} batches");
        assert_same(&ours, &reference, "mixed");
        assert_eq!(ours.result.receipts.len(), 12);
        // The contract call's storage is in the bundle, the created
        // account's original is the parent's absence, and the system
        // contracts ran around the batches.
        assert!(!ours.state.state[&addr(STORE)].storage.is_empty());
        assert_eq!(ours.state.state[&addr(FRESH)].original_info, None);
        assert!(!ours.state.state[&eip4788::BEACON_ROOTS_ADDRESS].storage.is_empty());
        assert!(!ours.state.state[&eip2935::HISTORY_STORAGE_ADDRESS].storage.is_empty());
    }

    /// The batches alone, nothing after them but the block's end.
    #[test]
    fn a_block_of_only_batched_transfers_equals_the_sequential_execution() {
        let batch = batch_part();
        let (ours, _) = parallel(&batch, &[]);
        assert_same(&ours, &stock(&block_of(&batch)), "transfers only");
    }

    /// A contract deployed serially at an address the batches funded: the
    /// account's code, nonce and storage come from the serial part, its
    /// original from the parent, as the sequential execution has them.
    #[test]
    fn a_serial_create_at_a_batch_funded_address_equals_the_sequential_execution() {
        let created = addr(4).create(0);
        // PUSH1 0x2a PUSH1 0 SSTORE STOP: storage and empty code.
        let init = Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x55, 0x00]);
        let batch = vec![transfer(1, 0, created, 500), transfer(3, 0, addr(2), 9)];
        let serial = vec![
            fee_call(4, 0, TxKind::Create, 3, 200_000, init, 100, 3),
            transfer(1, 1, created, 11),
        ];
        let all: Vec<_> = batch.iter().chain(&serial).cloned().collect();
        let reference = stock(&block_of(&all));
        let (ours, _) = parallel(&batch, &serial);
        assert_same(&ours, &reference, "create at a funded address");
        let account = &ours.state.state[&created];
        assert_eq!(account.original_info, None);
        assert!(!account.storage.is_empty());
        assert_eq!(account.info.as_ref().map(|i| i.balance), Some(U256::from(514u64)));
    }

    /// A partition made ahead and handed to the run gives the run it would
    /// have made itself; one for another count of keys is not used.
    #[test]
    fn a_partition_made_ahead_runs_like_the_one_the_run_makes() {
        let txs = vec![
            transfer(1, 0, addr(2), 1),
            transfer(3, 0, addr(4), 1),
            transfer(1, 1, addr(5), 2),
            transfer(4, 0, addr(1), 1),
            transfer(6, 0, addr(7), 1),
        ];
        let summary = |run: &ParallelRun<N42EvmConfig>| {
            run.executed.iter().map(|e| (e.index, e.result.tx_gas_used())).collect::<Vec<_>>()
        };
        let own = run_batches(&txs).expect("the batches run");
        let beneficiary = config().evm_env(block_of(&txs).header()).expect("env").block_env().beneficiary;
        let groups = partition_by_sender(&keys(&txs), beneficiary).expect("partitioned");
        crate::parallel_common::set_pre_partition(txs.len(), beneficiary, groups.clone());
        let ahead = run_batches(&txs).expect("the batches run");
        assert_eq!(summary(&ahead), summary(&own));
        assert_eq!(ahead.skipped, own.skipped);
        // Taken by that run: nothing is left for the next.
        assert!(crate::parallel_common::take_pre_partition(txs.len(), beneficiary).is_none());
        // Another count of keys: dropped, not used.
        crate::parallel_common::set_pre_partition(txs.len() + 1, beneficiary, groups);
        assert!(crate::parallel_common::take_pre_partition(txs.len(), beneficiary).is_none());
    }

    /// A transfer the EVM refuses (a nonce ahead of the sender's) is
    /// skipped with its sender's later ones; the rest execute.
    #[test]
    fn a_refused_transfer_is_skipped_with_its_senders_later_ones() {
        let txs = vec![transfer(1, 0, addr(2), 1), transfer(3, 5, addr(4), 1), transfer(3, 6, addr(4), 1), transfer(6, 0, addr(7), 1)];
        let run = run_batches(&txs).expect("the batches run");
        assert_eq!(run.skipped, vec![1, 2]);
        assert_eq!(run.executed.iter().map(|e| e.index).collect::<Vec<_>>(), vec![0, 3]);
    }

    /// A recipient that is also a sender is run with its payers, in
    /// candidate order: a credit that comes later does not fund an earlier
    /// spend, and the refused spend is skipped alone.
    #[test]
    fn a_future_credit_cannot_fund_an_earlier_spend() {
        let mut db = parent();
        db.insert_account_info(&addr(2), AccountInfo::empty().with_balance(U256::from(21_000u64 * 100)));
        let txs = vec![transfer(1, 0, addr(2), 1), transfer(2, 0, addr(3), 100), transfer(1, 1, addr(2), 99)];
        for direct in [false, true] {
            let run = run_on(&config(), &db, &txs, direct).expect("the batches run");
            assert_eq!(run.phases.groups, 1);
            assert_eq!(run.executed.iter().map(|e| e.index).collect::<Vec<_>>(), vec![0, 2], "direct {direct}");
            assert_eq!(run.skipped, vec![1]);
        }
    }

    /// The candidates' keys are the partition: a conversion that yields
    /// another sender or recipient ends the run.
    #[test]
    fn changed_candidate_identity_aborts_instead_of_using_another_partition() {
        let c = config();
        let txs = vec![transfer(1, 0, addr(2), 1)];
        let env = c.evm_env(block_of(&txs).header()).expect("env");
        let other = transfer(3, 0, addr(2), 1);
        let convert = |_: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(other.inner()), other.signer());
        let result = execute_batches(&c, &env, &keys(&txs), &convert, &|| Some(parent()), None);
        assert!(matches!(result, Err(Refused::NotParallel(NotParallel::Failed(0, _)))));
    }

    /// Two senders' long runs to one recipient, in several worker batches,
    /// with a withdrawal to a batch sender, the shared recipient and a
    /// created one.
    #[test]
    fn multiple_worker_batches_match_serial_on_shared_recipients() {
        let mut txs = Vec::new();
        for nonce in 0..2500 {
            for from in [1, 6] {
                txs.push(transfer(from, nonce, addr(7), 1 + nonce));
            }
        }
        txs.push(transfer(3, 0, addr(FRESH), 9));
        let block = block_with(&txs, 200_000_000);
        for direct in [false, true] {
            let run = run_on(&config(), &parent(), &txs, direct).expect("the batches run");
            assert!(run.skipped.is_empty());
            assert!(run.phases.batches >= 2);
            let ours = finish_on(&config(), parent(), &block, run, CacheScope::All).expect("the commit");
            assert_same(&ours, &stock(&block), "shared recipients");
        }
    }

    /// A block of transfers through the sharded path
    /// ([`execute_batches_sharded`], [`commit_detached`], the executor's
    /// own finish, [`crate::sharded_output::ShardedBlock`]): the bundle it
    /// materializes, the receipts and the gas equal the stock import's, and
    /// every account the sharded readers answer is the bundle's. Several
    /// batches credit the same new recipients (conflicts), zero-value
    /// transfers touch an account and leave it, and the fees go to the
    /// beneficiary (the executor's own change).
    #[test]
    fn the_sharded_build_equals_the_sequential_execution() {
        let mut txs = Vec::new();
        for from in 1..=29u64 {
            for nonce in 0..300u64 {
                let to = if nonce % 50 == 7 { addr(35) } else { addr(1_000 + (from * 7 + nonce) % 400) };
                let value = if to == addr(35) { 0 } else { 1 + nonce };
                txs.push(transfer(from, nonce, to, value));
            }
        }
        let built = block_with(&txs, 300_000_000);
        let header = built.header().clone();
        let body = BlockBody { transactions: built.body().transactions.clone(), ommers: Vec::new(), withdrawals: Some(Vec::new().into()) };
        let block = RecoveredBlock::new_unhashed(Block { header, body }, built.senders().to_vec());
        let reference = stock(&block);
        for direct in [false, true] {
            let c = config();
            let env = c.evm_env(block.header()).expect("env");
            let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(txs[i].inner()), txs[i].signer());
            let direct_path = direct.then(|| {
                DirectTransfers::of_env(&env, crate::direct_transfer::shape_of).expect("the fork has the direct path")
            });
            let db = parent();
            let run = execute_batches_sharded(&c, &env, &keys(&txs), &convert, &|| Some(db.clone()), direct_path.as_ref())
                .expect("the batches run");
            assert!(run.skipped.is_empty());
            assert!(run.phases.batches >= 3, "{} batches", run.phases.batches);
            assert!(run.merged.is_empty());
            let shards = run.sharded.expect("sharded");
            assert!(shards.conflicts() >= 100, "{} conflicts", shards.conflicts());

            use alloy_consensus::transaction::TxHashRef as _;
            let transactions = &block.body().transactions;
            let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
            let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(parent(), env.clone()), ctx);
            ex.apply_pre_execution_changes().expect("pre");
            let results: Vec<_> = run
                .executed
                .into_iter()
                .map(|e| {
                    let tx = &transactions[e.index];
                    (*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), e.result)
                })
                .collect();
            // The direct leg makes its receipts on their own thread
            // (`commit_detached_deferred`): the same receipts.
            let (receipts, committed) = if direct {
                let (receipts, committed) =
                    commit_detached_deferred::<_, TypesOf<N42EvmConfig>>(&mut ex, results).expect("the commit");
                (receipts.join().expect("the receipts"), committed)
            } else {
                commit_detached::<_, TypesOf<N42EvmConfig>>(&mut ex, results).expect("the commit")
            };
            // The same results through the one-pass commit on a fresh
            // executor: the same receipts and gas.
            {
                let rerun = execute_batches_sharded(&c, &env, &keys(&txs), &convert, &|| Some(db.clone()), direct_path.as_ref())
                    .expect("the batches run again");
                let mut again = c.block_executor_factory().create_executor(c.evm_with_env(parent(), env.clone()), c.context_for_block(block.sealed_block()).expect("ctx"));
                again.apply_pre_execution_changes().expect("pre");
                let (one_pass, one_pass_committed, fees) = commit_detached_with(&mut again, rerun.executed, |index, _| {
                    let tx = &transactions[index];
                    Ok((*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), alloy_primitives::U256::from(index)))
                })
                .expect("the one-pass commit");
                assert_eq!(one_pass, receipts, "one-pass receipts (direct {direct})");
                assert_eq!(one_pass_committed.gas_used, committed.gas_used);
                assert_eq!(fees, alloy_primitives::U256::from((0..txs.len()).sum::<usize>()));
            }
            // And through the late commit, its infos gathered one after
            // another and side by side: the hashes first, the receipts made
            // afterwards, the same.
            for (parallel_infos, ahead) in [(false, false), (true, false), (true, true)] {
                let rerun = execute_batches_sharded(&c, &env, &keys(&txs), &convert, &|| Some(db.clone()), direct_path.as_ref())
                    .expect("the batches run again");
                let mut again = c.block_executor_factory().create_executor(c.evm_with_env(parent(), env.clone()), c.context_for_block(block.sealed_block()).expect("ctx"));
                again.apply_pre_execution_changes().expect("pre");
                let info = |index: usize, _: u64| {
                    let tx = &transactions[index];
                    Ok((*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), alloy_primitives::U256::from(index)))
                };
                let (late, late_committed, fees, hashes) = if ahead {
                    // Gathered before there is an executor; dropped whole
                    // under another base fee or for another run's length.
                    let made = || late_parts(&rerun.executed, 7, info).expect("the parts");
                    assert!(made().made_for(8, txs.len()).is_none());
                    assert!(made().made_for(7, txs.len() - 1).is_none());
                    let parts = made().made_for(7, txs.len()).expect("the same base fee");
                    commit_late_parts(&mut again, rerun.executed, parts)
                } else {
                    commit_detached_late_as(&mut again, rerun.executed, info, parallel_infos)
                }
                .expect("the late commit");
                assert_eq!(hashes, transactions.iter().map(|tx| *tx.tx_hash()).collect::<Vec<_>>());
                assert_eq!(late.make(), receipts, "late receipts (direct {direct}, parallel infos {parallel_infos}, ahead {ahead})");
                assert_eq!(late_committed.gas_used, committed.gas_used);
                assert_eq!(fees, alloy_primitives::U256::from((0..txs.len()).sum::<usize>()));
            }
            let touched = if ex.keeps_touched() { run.touched } else { Vec::new() };
            let mut ours = ex.finish().expect("the executor's own end");
            let sharded = crate::sharded_output::ShardedBlock::new(shards, std::mem::take(&mut ours.state), touched)
                .expect("not stale");
            let mut spliced = receipts;
            spliced.append(&mut ours.result.receipts);
            ours.result.receipts = spliced;
            ours.result.gas_used += committed.gas_used;
            ours.state = sharded.materialize().expect("materializes");
            assert_same(&ours, &reference, &format!("sharded (direct {direct})"));
            assert!(restored_slots_for(restored_key(&config(), &block)).is_some(), "the hashes are recorded");
            for (address, account) in &reference.state.state {
                assert_eq!(sharded.account(address), Some(account), "{address}");
            }
            assert_eq!(sharded.accounts().len(), reference.state.state.len());
        }
    }

    /// `txs` through the batches on evm2 alone and with the direct path, on
    /// Cancun and on Prague: the same skipped set, the same results (status,
    /// gas, refund, floor, output, logs), the same touched accounts and,
    /// after the commit and the block's end, the same receipts, gas and
    /// bundle -- the stock import's, when nothing was skipped. `hits` is how
    /// many the direct path applied.
    fn direct_equals_evm2(name: &str, txs: &[Tx], hits: u64) {
        for prague in [false, true] {
            let c = config_on(prague);
            let name = format!("{name} (prague {prague})");
            let (evm, ours) = match (run_on(&c, &parent(), txs, false), run_on(&c, &parent(), txs, true)) {
                (Err(evm), Err(ours)) => {
                    assert_eq!(ours.to_string(), evm.to_string(), "{name}: the refusal");
                    assert_eq!(hits, 0, "{name}: refused, so nothing applied");
                    continue;
                }
                (Ok(evm), Ok(ours)) => (evm, ours),
                (evm, ours) => panic!("{name}: {:?} against {:?}", evm.map(|_| ()), ours.map(|_| ())),
            };
            assert_eq!(ours.phases.direct_hits, hits, "{name}: applied directly");
            assert_eq!(evm.phases.direct_hits, 0);
            assert_eq!(ours.skipped, evm.skipped, "{name}: skipped");
            let results = |run: &ParallelRun<N42EvmConfig>| {
                run.executed.iter().map(|e| (e.index, format!("{:?}", e.result))).collect::<Vec<_>>()
            };
            assert_eq!(results(&ours), results(&evm), "{name}: results");
            let touched = |run: &ParallelRun<N42EvmConfig>| {
                let mut touched: Vec<_> = run.touched.iter().map(|(a, i)| (*a, i.balance, i.nonce)).collect();
                touched.sort_unstable();
                touched.dedup();
                touched
            };
            assert_eq!(touched(&ours), touched(&evm), "{name}: touched");
            let whole = ours.skipped.is_empty();
            // The executed transfers alone are a block of their own.
            let kept: Vec<Tx> = ours.executed.iter().map(|e| txs[e.index].clone()).collect();
            let block = block_of(&kept);
            let finish = |run: ParallelRun<N42EvmConfig>| {
                let run = ParallelRun {
                    executed: run.executed.into_iter().enumerate().map(|(index, e)| Executed { index, ..e }).collect(),
                    skipped: Vec::new(),
                    ..run
                };
                finish_on(&c, parent(), &block, run, CacheScope::All).expect("the commit")
            };
            let ours = finish(ours);
            assert_same(&ours, &finish(evm), &name);
            if whole {
                assert_same(&ours, &stock_on(&c, parent(), &block), &name);
            }
        }
    }

    #[test]
    fn the_direct_path_equals_evm2_on_qualifying_transfers() {
        direct_equals_evm2("1559 to an existing account", &[transfer(1, 0, addr(2), 100)], 1);
        direct_equals_evm2("1559 creating its recipient", &[transfer(1, 0, addr(FRESH), 100)], 1);
        direct_equals_evm2("1559 over the intrinsic gas", &[tx(1, 0, addr(2), 100, 30_000, Bytes::new())], 1);
        direct_equals_evm2("legacy", &[legacy_tx(2, 0, addr(3), 7, Some(CHAIN_ID))], 1);
        direct_equals_evm2("2930 with an empty access list", &[eip2930_tx(3, addr(4), 9, Default::default())], 1);
        direct_equals_evm2("zero value to an existing account", &[transfer(4, 0, addr(5), 0)], 1);
        direct_equals_evm2("a zero tip to an existing beneficiary", &[fee_tx(4, 0, addr(5), 3, 7, 0)], 1);
    }

    #[test]
    fn the_direct_path_hands_everything_else_to_evm2() {
        let access_list = alloy_eips::eip2930::AccessList(vec![alloy_eips::eip2930::AccessListItem {
            address: addr(6),
            storage_keys: vec![B256::ZERO],
        }]);
        direct_equals_evm2("zero value to an empty account", &[transfer(1, 0, addr(FRESH), 0)], 0);
        direct_equals_evm2("to a contract", &[tx(1, 0, addr(STORE), 1, 100_000, Bytes::new())], 0);
        direct_equals_evm2("to a precompile", &[tx(1, 0, Address::with_last_byte(4), 1, 30_000, Bytes::new())], 0);
        direct_equals_evm2("to itself", &[transfer(2, 0, addr(2), 5)], 0);
        direct_equals_evm2("to the beneficiary", &[transfer(3, 0, addr(BENEFICIARY), 5)], 0);
        direct_equals_evm2("with input", &[tx(4, 0, addr(5), 1, 30_000, Bytes::from_static(&[1, 2]))], 0);
        direct_equals_evm2("2930 with an access list", &[eip2930_tx(5, addr(6), 1, access_list)], 0);
        direct_equals_evm2("value the sender lacks", &[transfer(POOR, 0, addr(2), TWO_TRANSFERS)], 0);
        direct_equals_evm2("a nonce ahead", &[transfer(6, 3, addr(2), 1)], 0);
        direct_equals_evm2("an intrinsic gas too low", &[tx(7, 0, addr(2), 1, 20_000, Bytes::new())], 0);
        direct_equals_evm2("a legacy transaction without a chain id", &[legacy_tx(8, 0, addr(3), 7, None)], 0);
        direct_equals_evm2("a fee cap under the base fee", &[fee_tx(9, 0, addr(3), 7, 6, 0)], 0);
        direct_equals_evm2("a priority fee over the fee cap", &[fee_tx(9, 0, addr(3), 7, 10, 11)], 0);
        direct_equals_evm2("a sender with a delegation", &[transfer(DELEGATED, 0, addr(3), 7)], 0);
    }

    #[test]
    fn the_direct_path_equals_evm2_on_sender_runs() {
        let run: Vec<_> = (0..6).map(|n| transfer(1, n, addr(10 + n), 100 + n)).collect();
        direct_equals_evm2("a run of six", &run, 6);
        let gap = vec![transfer(1, 0, addr(2), 1), transfer(1, 1, addr(3), 1), transfer(1, 3, addr(4), 1), transfer(1, 4, addr(5), 1)];
        direct_equals_evm2("a nonce gap", &gap, 2);
        let poor: Vec<_> = (0..4).map(|n| transfer(POOR, n, addr(2 + n), 1_000)).collect();
        direct_equals_evm2("the balance running out mid-run", &poor, 2);
        // 2 is paid by 1, then spends; 3 is paid by 2 and spends after: one
        // group on this chain (`partition_by_sender`).
        let chained = vec![transfer(1, 0, addr(2), 5_000), transfer(2, 0, addr(3), 4_000), transfer(3, 0, addr(4), 3_000), transfer(1, 1, addr(3), 1)];
        direct_equals_evm2("a recipient that sends later", &chained, 4);
        direct_equals_evm2("zero value to an empty account mid-run", &[transfer(1, 0, addr(2), 1), transfer(1, 1, addr(FRESH), 0)], 1);
        direct_equals_evm2("to a precompile after a transfer", &[transfer(1, 0, addr(2), 1), transfer(1, 1, Address::with_last_byte(4), 1)], 1);
        // The N42 randomness precompile sits above the Ethereum range.
        direct_equals_evm2("to the randomness precompile after a transfer", &[transfer(1, 0, addr(2), 1), transfer(1, 1, alloy_primitives::address!("0000000000000000000000000000000000000302"), 1)], 1);
        // The created account spends in its payer's group, after the credit.
        direct_equals_evm2("a creating transfer then the created spending", &[transfer(1, 0, addr(FRESH), 1_000_000_000_000_000), transfer(FRESH, 0, addr(5), 1)], 2);
    }

    fn import_on(c: &N42EvmConfig, db: &CacheDB<EmptyDB>, block: &RecoveredBlock<Block>) -> Result<(Output, ImportStats), Refused> {
        import_block(c, block, db.clone(), &|| Some(db.clone()))
    }

    fn import(block: &RecoveredBlock<Block>) -> Result<(Output, ImportStats), Refused> {
        import_on(&config(), &parent(), block)
    }

    /// A mixed block -- batched transfers (shared recipients, a created
    /// recipient), then a serial tail that calls a contract that writes
    /// storage, spends what the batches credited, sends from a batch sender
    /// again and pays the beneficiary, then the withdrawals (one to a batch
    /// recipient) -- imported in parallel gives the stock import's receipts
    /// and bundle.
    #[test]
    fn the_parallel_import_of_a_mixed_block_equals_the_stock_import() {
        // The tail opens with the contract call: the transfers after it are
        // the tail's, not the batches'.
        let mut tail = serial_part();
        tail.rotate_right(1);
        let txs: Vec<_> = batch_part().into_iter().chain(tail).collect();
        let block = block_of(&txs);
        let before = imports_parallel();
        let (ours, stats) = import(&block).expect("the parallel import");
        assert!(restored_slots_for(restored_key(&config(), &block)).is_some());
        assert_eq!(
            stats.restored_key,
            Some(restored_key(&config(), &block)),
            "the key the root job makes"
        );
        // Process-wide, and the tests run beside each other.
        assert!(imports_parallel() > before);
        assert_eq!((stats.txs, stats.tail), (7, 5), "{stats:?}");
        assert_eq!(stats.cached, stats.accounts, "a tail follows: every batch account cached");
        assert_same(&ours, &stock(&block), "mixed import");
        assert!(!ours.state.state[&addr(STORE)].storage.is_empty());
        assert_eq!(ours.state.state[&addr(FRESH)].original_info, None);
    }

    /// Leading transfers that spend in-block credits run in their payer's
    /// group, in block order, an account the block creates included.
    #[test]
    fn leading_transfers_that_spend_in_block_credits_import() {
        let block = block_of(&[transfer(1, 0, addr(2), 100), transfer(2, 0, addr(9), 50), transfer(9, 0, addr(1), 7)]);
        let (ours, stats) = import(&block).expect("the parallel import");
        assert_eq!((stats.txs, stats.tail), (3, 0), "{stats:?}");
        assert_same(&ours, &stock(&block), "in-block credits");
        let created = block_of(&[transfer(3, 0, addr(FRESH), 100_000_000_000_000_000), transfer(FRESH, 0, addr(11), 10)]);
        let (ours, _) = import(&created).expect("the parallel import");
        assert_same(&ours, &stock(&created), "the created account spends");
    }

    /// A block of transfers only caches just the withdrawal recipients
    /// among the batch accounts and still equals the stock import.
    #[test]
    fn a_block_of_transfers_imports_with_only_the_withdrawal_recipients_cached() {
        let block = block_of(&batch_part());
        let (ours, stats) = import(&block).expect("the parallel import");
        assert_eq!((stats.txs, stats.tail), (7, 0), "{stats:?}");
        assert_eq!(stats.cached, 2, "addr(7) and the created recipient, both withdrawal recipients");
        assert!(stats.accounts > stats.cached);
        assert_same(&ours, &stock(&block), "transfers-only import");
    }

    /// What the parallel import leaves to the serial one: a block that
    /// opens with a contract call, a transfer the batches' EVM refuses or
    /// that runs code, a view of the parent that cannot be opened, and a
    /// transaction over the block's remaining gas.
    #[test]
    fn a_refused_import_leaves_the_block_to_the_serial_import() {
        let refused = imports_refused();
        let call_first: Vec<_> = serial_part().into_iter().rev().collect();
        assert!(matches!(import(&block_of(&call_first)), Err(Refused::NotParallel(NotParallel::NotATransfer(0)))));
        assert!(imports_refused() > refused);
        // A transfer to a contract runs code: skipped on the batches, so the
        // block goes serial.
        let to_contract = vec![transfer(1, 0, addr(2), 1), tx(4, 0, addr(STORE), 0, 100_000, Bytes::new())];
        assert!(matches!(import(&block_of(&to_contract)), Err(Refused::NotParallel(NotParallel::Failed(1, _)))));
        let block = block_of(&batch_part());
        let db = parent();
        let none = import_block(&config(), &block, db, &|| None::<CacheDB<EmptyDB>>);
        assert!(matches!(none, Err(Refused::NotParallel(NotParallel::NoState))));
        let small = block_with(&batch_part(), 42_000);
        assert!(matches!(import(&small), Err(Refused::InclusionGas(2))), "the third transfer does not fit");
    }

    /// The inclusion check is the stock one in both regimes: one counter
    /// before EIP-8037; after it the capped limit against the regular gas
    /// left and the whole limit against the state gas left.
    #[test]
    fn the_inclusion_check_follows_the_stock_executor_in_both_regimes() {
        const CAP: u64 = 1 << 24;
        const LIMIT: u64 = 480_000_000;
        let used = |cumulative, regular, state| BlockGasUsed { cumulative, regular, state };
        let one = InclusionGas::new(LIMIT, CAP, false);
        // One counter: only the capped limit is checked.
        assert!(one.fits(1_000_000_000, used(0, 0, 0)));
        assert!(one.fits(CAP, used(LIMIT - CAP, 0, 0)));
        assert!(!one.fits(CAP, used(LIMIT - CAP + 1, 0, 0)));
        let two = InclusionGas::new(LIMIT, CAP, true);
        // A limit above the block's can never fit the state gas left.
        assert!(!two.fits(1_000_000_000, used(0, 0, 0)));
        assert!(two.fits(LIMIT, used(0, 0, 0)));
        assert!(!two.fits(LIMIT, used(21_000, 21_000, 1)));
        // Regular gas left bounds the capped limit only.
        assert!(two.fits(101_000_000, used(LIMIT, LIMIT - CAP, 0)));
        assert!(!two.fits(101_000_000, used(LIMIT, LIMIT - CAP + 1, 0)));
        // Five 65,536-byte creates (100,453,680 state gas each, limit 101M):
        // the fifth does not fit a 480M block.
        let create = used(100_504_383, 50_703, 100_453_680);
        let five = (0..5).map(|i| (i, 101_000_000, create));
        assert_eq!(two.check(five.clone()), Err(4));
        assert_eq!(two.check(five.take(4)), Ok(()));
        // A transfer at the head of a block with a limit above the block's:
        // the stock executor refuses it, and so does the check.
        let transfer = used(21_000, 21_000, 0);
        assert_eq!(two.check([(0, 1_000_000_000, transfer)]), Err(0));
        assert_eq!(one.check([(0, 1_000_000_000, transfer)]), Ok(()));
    }

    /// A pre-execution system call that changes a batch account: the
    /// batches ran on the parent's value, so the cache half refuses with
    /// the executor as it was, and the serial execution of the block from
    /// there is the stock one.
    #[test]
    fn a_pre_execution_change_to_a_batch_account_declines_with_the_executor_unchanged() {
        let c = config();
        let mut db = parent();
        // The beacon roots contract pays its balance to a batch recipient.
        let mut pre = vec![0x73];
        pre.extend_from_slice(addr(2).as_slice());
        pre.push(0xff); // SELFDESTRUCT(addr(2)), the code kept under EIP-6780.
        code(&mut db, eip4788::BEACON_ROOTS_ADDRESS, pre.into(), 1_000_000_000);
        let txs = batch_part();
        let block = block_of(&txs);
        let run = run_on(&c, &db, &txs, true).expect("the batches run");
        let err = finish_on(&c, db.clone(), &block, run, CacheScope::All).expect_err("the cache half refuses");
        assert!(matches!(err, Refused::Cache(address) if address == addr(2)), "{err:?}");
        assert!(err.executor_untouched());
        assert!(matches!(import_on(&c, &db, &block), Err(Refused::Cache(_))));

        // Refused, the executor goes on serially from where it was.
        let env = c.evm_env(block.header()).expect("env");
        let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
        let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(db.clone(), env), ctx);
        ex.apply_pre_execution_changes().expect("pre");
        let run = run_on(&c, &db, &txs, true).expect("the batches run");
        let before = ex.evm_mut().overlay_db_mut().cache.accounts.clone();
        assert!(commit_run(&mut ex, std::iter::empty(), run.merged, run.touched, CacheScope::All).is_err());
        assert_eq!(ex.evm_mut().overlay_db_mut().cache.accounts, before, "nothing written");
        assert!(ex.receipts().is_empty());
        for (tx, sender) in block.body().transactions.iter().zip(block.senders()) {
            ex.execute_transaction(Recovered::new_unchecked(tx, *sender)).expect("the transaction executes");
        }
        let serial = ex.finish().expect("the block finishes");
        assert_same(&serial, &stock_on(&c, db, &block), "the serial fallback");
    }

    /// An account a block touches and leaves unchanged is in the bundle at
    /// its parent value on every path (`restored_slots`): every transfer of
    /// the block pays a zero tip, so the funded beneficiary is credited
    /// nothing, and two of them send nothing to a funded account that stays
    /// as it was. The stock import, the batches on evm2, the batches with
    /// the direct path and the follower's import give one bundle.
    #[test]
    fn a_touched_and_unchanged_account_is_the_same_on_every_path() {
        let unchanged = addr(5);
        let beneficiary = addr(BENEFICIARY);
        let txs = vec![
            fee_tx(1, 0, addr(2), 100, 100, 0),
            fee_tx(3, 0, unchanged, 0, 100, 0),
            fee_tx(6, 0, addr(7), 400, 100, 0),
            fee_tx(8, 0, unchanged, 0, 100, 0),
            fee_tx(11, 0, addr(12), 6, 100, 0),
            fee_tx(11, 1, addr(13), 7, 100, 0),
        ];
        let block = block_of(&txs);
        for prague in [false, true] {
            let c = config_on(prague);
            let reference = stock_on(&c, parent(), &block);
            for address in [beneficiary, unchanged] {
                let account = &reference.state.state[&address];
                assert_eq!(account.info, account.original_info, "{address} is unchanged");
            }
            for direct in [false, true] {
                let what = format!("the batches (direct {direct}, prague {prague})");
                let run = run_on(&c, &parent(), &txs, direct).expect("the batches run");
                assert!(run.skipped.is_empty(), "{what}: skipped {:?}", run.skipped);
                assert_eq!(run.phases.direct_hits > 0, direct, "{what}: applied directly");
                assert!(run.merged.get(&unchanged).is_none() && run.merged.get(&beneficiary).is_none());
                // The block's end reads the withdrawal recipients.
                let paid: Vec<Address> = withdrawals().iter().map(|w| w.address).collect();
                for scope in [CacheScope::All, CacheScope::Only(&paid)] {
                    let run = run_on(&c, &parent(), &txs, direct).expect("the batches run");
                    let ours = finish_on(&c, parent(), &block, run, scope).expect("the commit");
                    assert_same(&ours, &reference, &what);
                }
            }
            let (ours, stats) = import_on(&c, &parent(), &block).expect("the parallel import");
            assert_eq!((stats.txs, stats.tail), (txs.len(), 0), "{stats:?}");
            assert_same(&ours, &reference, "import_block");
        }
    }

    /// From gov5's `unchangedAccountNoOpTime` the root leaves the touched and
    /// unchanged accounts out, so no path puts them into the bundle; a chain
    /// whose rule lies in the future still gets them. Every path agrees
    /// either way.
    #[test]
    fn a_touched_and_unchanged_account_follows_the_gov5_rule_time() {
        let unchanged = addr(5);
        let beneficiary = addr(BENEFICIARY);
        let txs = vec![
            fee_tx(1, 0, addr(2), 100, 100, 0),
            fee_tx(3, 0, unchanged, 0, 100, 0),
            fee_tx(6, 0, addr(7), 400, 100, 0),
            fee_tx(8, 0, unchanged, 0, 100, 0),
        ];
        let block = block_of(&txs);
        let config_with = |rule: u64| {
            let mut chain = n42_chainspec::n42_dev_chainspec();
            let chain_mut = std::sync::Arc::make_mut(&mut chain);
            chain_mut
                .hardforks
                .insert(reth_chainspec::EthereumHardfork::Prague, reth_chainspec::ForkCondition::Timestamp(0));
            chain_mut.genesis.config.prague_time = Some(0);
            chain_mut
                .genesis
                .config
                .extra_fields
                .insert("unchangedAccountNoOpTime".to_string(), serde_json::json!(rule));
            N42EvmConfig::with_evm_factory(chain, crate::N42EvmFactory::with_fast_transfers(false))
        };
        for (rule, kept) in [(0, false), (u64::MAX, true)] {
            let c = config_with(rule);
            let reference = stock_on(&c, parent(), &block);
            for address in [beneficiary, unchanged] {
                assert_eq!(
                    reference.state.state.contains_key(&address),
                    kept,
                    "rule at {rule}: {address} in the bundle"
                );
            }
            for direct in [false, true] {
                let what = format!("the batches (direct {direct}, rule at {rule})");
                let run = run_on(&c, &parent(), &txs, direct).expect("the batches run");
                let ours = finish_on(&c, parent(), &block, run, CacheScope::All).expect("the commit");
                assert_same(&ours, &reference, &what);
            }
            let (ours, _) = import_on(&c, &parent(), &block).expect("the parallel import");
            assert_same(&ours, &reference, "import_block");
        }
    }

    /// The cache half refuses, writing nothing, when the executor already
    /// holds a batch account at another value than the batches' original.
    #[test]
    fn the_cache_half_refuses_an_account_the_executor_holds_otherwise() {
        use evm2::evm::Database as _;
        let run = run_batches(&batch_part()).expect("the batches run");
        let mut overlay = parent();
        overlay.insert_account_info(&addr(2), AccountInfo::empty().with_balance(U256::from(5u64)));
        let before = overlay.cache.accounts.clone();
        assert_eq!(install_cache(&mut overlay, &run.merged), Err(addr(2)));
        assert_eq!(install_cache_only(&mut overlay, &run.merged, &[]), Err(addr(2)));
        assert_eq!(overlay.cache.accounts, before, "nothing written");
        // Held at the parent's value it is overwritten.
        let mut overlay = parent();
        assert_eq!(install_cache(&mut overlay, &run.merged), Ok(run.merged.len()));
        assert_eq!(
            overlay.get_account(&addr(2)).expect("read").map(|i| i.balance),
            run.merged.get(&addr(2)).map(|i| i.balance)
        );
    }

    /// The parent's accounts behind an `Arc`: a batch's view costs nothing
    /// to open, as the node's does.
    #[derive(Clone)]
    struct SharedDb(std::sync::Arc<alloy_primitives::map::AddressMap<AccountInfo>>);

    impl evm2::evm::Database for SharedDb {
        type Error = std::convert::Infallible;

        fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(self.0.get(address).cloned())
        }

        fn get_code_by_hash(&mut self, hash: &B256) -> Result<Bytecode, Self::Error> {
            Ok(self.0.values().find(|i| i.code_hash == *hash).and_then(|i| i.code.clone()).unwrap_or_default())
        }

        fn get_storage(&mut self, _: &Address, _: &U256) -> Result<U256, Self::Error> {
            Ok(U256::ZERO)
        }

        fn get_block_hash(&mut self, _: &U256) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    /// The leader's stages for a full block of plain transfers, timed: the
    /// batches with their merge, the commit of the receipts and the
    /// executor's finish with the fold. `N42_BENCH_TXS` transfers (95,238 by
    /// default) between as many senders and recipients, `N42_BENCH_ROUNDS`
    /// rounds (12), on the build pool (`N42_PARALLEL_BUILD_THREADS`).
    ///
    /// `cargo test --release -p n42-execution --lib leader_stages -- --ignored --nocapture`
    #[test]
    #[ignore = "timing run, not a check"]
    fn leader_stages_of_a_full_block_of_transfers() {
        use alloy_consensus::transaction::TxHashRef as _;
        let var = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default);
        let (count, rounds) = (var("N42_BENCH_TXS", 95_238) as u64, var("N42_BENCH_ROUNDS", 12));
        const BASE: u64 = 0x100_0000;
        let mut accounts = std::mem::take(&mut parent().cache.accounts)
            .into_iter()
            .filter_map(|(address, info)| Some((address, info?)))
            .collect::<alloy_primitives::map::AddressMap<_>>();
        for i in 0..2 * count {
            accounts.insert(addr(BASE + i), AccountInfo::empty().with_balance(U256::from(FUND)));
        }
        let db = SharedDb(std::sync::Arc::new(accounts));
        // `N42_BENCH_RECIPIENTS`: that many recipients, each credited by
        // transfers in many batches (every transfer its own by default).
        let recipients = var("N42_BENCH_RECIPIENTS", count as usize) as u64;
        let txs: Vec<Tx> =
            (0..count).map(|i| transfer(BASE + i, 0, addr(BASE + count + i % recipients), 1_000)).collect();
        let block = block_with(&txs, count * 21_000);
        let hashes: Vec<B256> = block.body().transactions.iter().map(|tx| *tx.tx_hash()).collect();
        let types: Vec<N42TxType> =
            block.body().transactions.iter().map(alloy_consensus::TransactionEnvelope::tx_type).collect();
        let c = config();
        let env = c.evm_env(block.header()).expect("env");
        let keys = keys(&txs);
        let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(txs[i].inner()), txs[i].signer());
        let direct = DirectTransfers::of_env(&env, crate::direct_transfer::shape_of).expect("the fork has the direct path");
        println!(
            "txs={count} threads={} sizes: account={} revert={} info={}",
            build_pool().current_num_threads(),
            size_of::<(Address, evm2::block::bundle_state::BundleAccount)>(),
            size_of::<(Address, evm2::block::bundle_state::AccountRevert)>(),
            size_of::<AccountInfo>(),
        );
        let ms = |at: std::time::Instant| at.elapsed().as_secs_f64() * 1e3;
        let mut rows: Vec<[f64; 7]> = Vec::new();
        // `N42_BENCH_SHARDED=1`: the sharded path (REFACTOR-E1 rev 2), its
        // critical path (batches with the shards' index, the detached
        // commit, the executor's own finish, the sharded block, the QMDB
        // operations' account list) and the bundle made off the path.
        if std::env::var("N42_BENCH_SHARDED").is_ok_and(|v| v == "1") {
            let mut rows: Vec<[f64; 7]> = Vec::new();
            for round in 0..rounds {
                let at = std::time::Instant::now();
                let run = execute_batches_sharded(&c, &env, &keys, &convert, &|| Some(db.clone()), Some(&direct))
                    .expect("the batches run");
                let run_ms = ms(at);
                let phases = run.phases;
                let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
                let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(db.clone(), env.clone()), ctx);
                ex.apply_pre_execution_changes().expect("pre");
                let at = std::time::Instant::now();
                let results: Vec<_> = run.executed.into_iter().map(|e| (hashes[e.index], types[e.index], e.result)).collect();
                let (receipts, _) = commit_detached::<_, TypesOf<N42EvmConfig>>(&mut ex, results).expect("the commit");
                let commit_ms = ms(at);
                let at = std::time::Instant::now();
                let out = ex.finish().expect("the executor's own end");
                let shards = run.sharded.expect("sharded");
                let conflicts = shards.conflicts();
                let sharded = crate::sharded_output::ShardedBlock::new(shards, out.state, Vec::new()).expect("not stale");
                let finish_ms = ms(at);
                let at = std::time::Instant::now();
                let listed = build_pool().install(|| sharded.accounts().len());
                let list_ms = ms(at);
                let at = std::time::Instant::now();
                let bundle = sharded.materialize().expect("materializes");
                let materialize_ms = ms(at);
                assert_eq!(bundle.state.len(), listed);
                assert!(listed as u64 >= count + recipients, "every sender and recipient");
                let at = std::time::Instant::now();
                drop((bundle, sharded, receipts));
                let drop_ms = ms(at);
                println!(
                    "round {round}: sharded run {run_ms:.1} (partition {} batches {} index {}) conflicts {conflicts} commit {commit_ms:.1} finish {finish_ms:.1} list {list_ms:.1} | off path: materialize {materialize_ms:.1} drop {drop_ms:.1}",
                    phases.partition_ms, phases.groups_ms, phases.merge_ms
                );
                rows.push([run_ms, phases.groups_ms as f64, phases.merge_ms as f64, commit_ms, finish_ms, list_ms, materialize_ms]);
            }
            let median = |k: usize| {
                let mut v: Vec<f64> = rows.iter().skip(2).map(|r| r[k]).collect();
                v.sort_by(f64::total_cmp);
                v[v.len() / 2]
            };
            println!(
                "SHARDED_STAGES median_ms run={:.1} batches={:.0} index={:.0} commit={:.1} finish={:.1} list={:.1} materialize_off_path={:.1}",
                median(0), median(1), median(2), median(3), median(4), median(5), median(6)
            );
            return;
        }
        for round in 0..rounds {
            let at = std::time::Instant::now();
            let run = execute_batches(&c, &env, &keys, &convert, &|| Some(db.clone()), Some(&direct)).expect("the batches run");
            let run_ms = ms(at);
            let phases = run.phases;
            assert_eq!(run.executed.len() as u64, count);
            let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
            let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(db.clone(), env.clone()), ctx);
            ex.apply_pre_execution_changes().expect("pre");
            let at = std::time::Instant::now();
            let results = run.executed.into_iter().map(|e| (hashes[e.index], types[e.index], e.result));
            commit_run(&mut ex, results, run.merged, run.touched, CacheScope::Only(&[])).expect("the commit");
            let commit_ms = ms(at);
            let at = std::time::Instant::now();
            let out = ex.finish().expect("the block finishes with the fold");
            let finish_ms = ms(at);
            let split = crate::restored_slots::last_finish_split_us();
            println!("round {round}: finish split us file={} inner={} fold={} touched={}", split[0], split[1], split[2], split[3]);
            assert!(out.state.state.len() as u64 >= count + recipients, "every sender and recipient");
            let at = std::time::Instant::now();
            drop(out);
            let drop_ms = ms(at);
            println!(
                "round {round}: run {run_ms:.1} (partition {} batches {} collect {} merge {}) commit {commit_ms:.1} finish {finish_ms:.1} drop {drop_ms:.1}",
                phases.partition_ms, phases.groups_ms, phases.collect_ms, phases.merge_ms
            );
            rows.push([run_ms, phases.partition_ms as f64, phases.groups_ms as f64, phases.collect_ms as f64, commit_ms, finish_ms, drop_ms]);
        }
        let median = |k: usize| {
            let mut v: Vec<f64> = rows.iter().skip(2).map(|r| r[k]).collect();
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        println!(
            "LEADER_STAGES median_ms run={:.1} partition={:.0} batches={:.0} collect={:.0} commit={:.1} finish={:.1} drop={:.1}",
            median(0), median(1), median(2), median(3), median(4), median(5), median(6)
        );
    }

    /// A block's run made ahead on its parent's batches alone
    /// (`crate::ahead`) against the run on the parent's final state: the
    /// parent's executor credits fees and withdrawals after its batches, so
    /// the two views differ exactly on the parent's patch.
    mod ahead {
        use super::*;
        use crate::{
            ahead::{OverDb, Rejected, check_run},
            sharded_output::ShardedBlock,
        };
        use std::sync::{Arc, atomic::AtomicBool};

        /// The block's run, finished on an executor over `db` (the parent's
        /// final state): its sharded block and its output, the bundle
        /// materialized.
        fn finish(c: &N42EvmConfig, db: CacheDB<EmptyDB>, block: &RecoveredBlock<Block>, run: ParallelRun<N42EvmConfig>) -> (Arc<ShardedBlock>, Output) {
            use alloy_consensus::transaction::TxHashRef as _;
            let transactions = &block.body().transactions;
            let env = c.evm_env(block.header()).expect("env");
            let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
            let mut ex = c.block_executor_factory().create_executor(c.evm_with_env(db, env), ctx);
            ex.apply_pre_execution_changes().expect("pre");
            let results: Vec<_> = run
                .executed
                .into_iter()
                .map(|e| {
                    let tx = &transactions[e.index];
                    (*tx.tx_hash(), alloy_consensus::TransactionEnvelope::tx_type(tx), e.result)
                })
                .collect();
            let (receipts, committed) = commit_detached::<_, TypesOf<N42EvmConfig>>(&mut ex, results).expect("the commit");
            let touched = if ex.keeps_touched() { run.touched } else { Vec::new() };
            let mut out = ex.finish().expect("the executor's own end");
            let block = ShardedBlock::new(run.sharded.expect("sharded"), std::mem::take(&mut out.state), touched)
                .expect("not stale");
            let mut spliced = receipts;
            spliced.append(&mut out.result.receipts);
            out.result.receipts = spliced;
            out.result.gas_used += committed.gas_used;
            out.state = block.materialize().expect("materializes");
            (Arc::new(block), out)
        }

        /// `db` after a block whose bundle is `bundle`.
        fn after(mut db: CacheDB<EmptyDB>, bundle: &evm2::block::bundle_state::BundleState) -> CacheDB<EmptyDB> {
            for (address, account) in &bundle.state {
                let info = account.info.clone().unwrap_or_default();
                db.insert_account_info(address, info);
                for (slot, value) in &account.storage {
                    db.insert_account_storage(address, slot, &value.present_value);
                }
            }
            db
        }

        fn run<D: evm2::evm::Database + Send + 'static>(c: &N42EvmConfig, block: &RecoveredBlock<Block>, txs: &[Tx], open: &(dyn Fn() -> Option<D> + Sync)) -> ParallelRun<N42EvmConfig> {
            let env = c.evm_env(block.header()).expect("env");
            let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(txs[i].inner()), txs[i].signer());
            let direct = DirectTransfers::of_env(&env, crate::direct_transfer::shape_of).expect("the fork has the direct path");
            execute_batches_sharded(c, &env, &keys(txs), &convert, open, Some(&direct)).expect("the batches run")
        }

        /// The parent: transfers between funded accounts and to fresh ones
        /// (100 and up), with the withdrawals to 7 and FRESH, its fees to
        /// the beneficiary.
        fn parent_block() -> (Vec<Tx>, Arc<ShardedBlock>, CacheDB<EmptyDB>) {
            let c = config();
            let mut txs = Vec::new();
            for from in 1..=12u64 {
                if from == 7 {
                    continue;
                }
                for nonce in 0..20u64 {
                    txs.push(transfer(from, nonce, addr(100 + (from * 13 + nonce) % 60), 1_000_000_000_000_000 + nonce));
                }
            }
            let block = block_with(&txs, 300_000_000);
            let db = parent();
            let ran = run(&c, &block, &txs, &|| Some(db.clone()));
            let (sharded, out) = finish(&c, parent(), &block, ran);
            let patched: Vec<Address> = sharded.patched().map(|(address, _)| *address).collect();
            assert!(patched.contains(&addr(7)) && patched.contains(&addr(FRESH)), "the withdrawals are the parent's patch");
            // The fees are paid inside the batches: the beneficiary is the
            // parent's shards' (at its final value), not its patch.
            assert!(!patched.contains(&addr(BENEFICIARY)), "the fees are not the parent's patch");
            assert!(sharded.shards_shared().holds(&addr(BENEFICIARY)), "the fees are the parent's shards'");
            (txs, sharded, after(parent(), &out.state))
        }

        fn ahead_and_final(child: &[Tx]) -> (ParallelRun<N42EvmConfig>, ParallelRun<N42EvmConfig>, Arc<ShardedBlock>, CacheDB<EmptyDB>, bool) {
            let c = config();
            let (_, parent_block, final_db) = parent_block();
            let block = block_with(child, 300_000_000);
            let shards = Arc::clone(parent_block.shards_shared());
            let asked = Arc::new(AtomicBool::new(false));
            let number = block.header().number - 1;
            let ahead = run(&c, &block, child, &|| {
                Some(OverDb::hiding(Arc::clone(&shards), parent(), number, Arc::clone(&asked)))
            });
            let plain = run(&c, &block, child, &|| Some(final_db.clone()));
            let asked = asked.load(std::sync::atomic::Ordering::Relaxed);
            (ahead, plain, parent_block, final_db, asked)
        }

        #[test]
        fn a_run_made_ahead_and_adopted_is_the_run_on_the_parents_final_state() {
            // The parent's senders again, the accounts it created spending
            // what it credited them, and senders it did not touch.
            let mut child = Vec::new();
            for from in 1..=6u64 {
                child.push(transfer(from, 20, addr(200 + from), 5));
            }
            for i in 0..30u64 {
                child.push(transfer(100 + i, 0, addr(300 + i), 1_000 + i));
            }
            for from in 13..=29u64 {
                if from == POOR || from == FRESH {
                    continue;
                }
                child.push(transfer(from, 0, addr(100 + from % 60), 7));
            }
            let (ahead, plain, made, final_db, asked) = ahead_and_final(&child);
            let patched: Vec<Address> = made.patched().map(|(address, _)| *address).collect();
            assert_eq!(check_run(&ahead, child.len(), patched.iter().copied(), asked), Ok(()), "adopted");
            assert_eq!(check_run(&plain, child.len(), patched.iter().copied(), false), Ok(()));
            assert_eq!(ahead.skipped, plain.skipped);
            let results = |run: &ParallelRun<N42EvmConfig>| {
                run.executed.iter().map(|e| (e.index, format!("{:?}", e.result))).collect::<Vec<_>>()
            };
            assert_eq!(results(&ahead), results(&plain), "results");
            let touched = |run: &ParallelRun<N42EvmConfig>| {
                let mut touched: Vec<_> = run.touched.iter().map(|(a, i)| (*a, i.balance, i.nonce)).collect();
                touched.sort_unstable();
                touched
            };
            assert_eq!(touched(&ahead), touched(&plain), "touched");
            let c = config();
            let block = block_with(&child, 300_000_000);
            let (ahead_block, ahead_out) = finish(&c, final_db.clone(), &block, ahead);
            let (plain_block, plain_out) = finish(&c, final_db.clone(), &block, plain);
            assert_same(&ahead_out, &plain_out, "the child block made ahead");
            assert_eq!(ahead_block.accounts().len(), plain_block.accounts().len());
            // And the plain run is the stock import on the parent's state.
            assert_same(&plain_out, &stock_on(&c, final_db, &block), "the child block, stock");
        }

        #[test]
        fn a_run_touching_the_parents_patch_is_not_adopted() {
            let base = |extra: Tx| {
                let mut child: Vec<Tx> = (13..=20u64).map(|from| transfer(from, 0, addr(400 + from), 3)).collect();
                child.push(extra);
                child
            };
            // Spending a withdrawal, paying into one, a fresh account the
            // withdrawal created: each reads an account the parent's finish
            // changed after its batches.
            for (extra, what) in [
                (transfer(7, 0, addr(500), 9), "a withdrawal recipient spends"),
                (transfer(21, 0, addr(7), 9), "a withdrawal recipient is paid"),
                (transfer(22, 0, addr(FRESH), 9), "the withdrawal-created account is paid"),
            ] {
                let child = base(extra);
                let (ahead, plain, made, _, asked) = ahead_and_final(&child);
                let patched: Vec<Address> = made.patched().map(|(address, _)| *address).collect();
                assert!(
                    matches!(check_run(&ahead, child.len(), patched.iter().copied(), asked), Err(Rejected::Patched(_))),
                    "{what}: not adopted"
                );
                // The plain run is what the build then uses; the check does
                // not depend on the view, so it refuses it as well -- the
                // caller only checks runs made ahead.
                assert!(check_run(&plain, child.len(), patched.iter().copied(), false).is_err(), "{what}");
            }
            // The beneficiary: a run with a transfer to or from it is refused
            // as a whole (`TouchesBeneficiary`), so there is no run to adopt
            // (the node's "refused").
            let c = config();
            let (_, made, _) = parent_block();
            let shards = Arc::clone(made.shards_shared());
            for (extra, what) in [
                (transfer(23, 0, addr(BENEFICIARY), 9), "the beneficiary is paid"),
                (transfer(BENEFICIARY, 0, addr(501), 1), "the beneficiary spends"),
            ] {
                let child = base(extra);
                let block = block_with(&child, 300_000_000);
                let env = c.evm_env(block.header()).expect("env");
                let convert = |i: usize| Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(child[i].inner()), child[i].signer());
                let direct = DirectTransfers::of_env(&env, crate::direct_transfer::shape_of).expect("the direct path");
                let number = block.header().number - 1;
                let open = || Some(OverDb::hiding(Arc::clone(&shards), parent(), number, Arc::new(AtomicBool::new(false))));
                let ran = execute_batches_sharded(&c, &env, &keys(&child), &convert, &open, Some(&direct));
                assert!(matches!(ran, Err(Refused::NotParallel(_))), "{what}: refused, nothing to adopt");
            }
        }

        /// A child of transfers, with the state after its parent, the
        /// parent's accounts as a follower files them, and a run of the
        /// child on those over the grandparent's state.
        fn filed_child(child: &[Tx]) -> (RecoveredBlock<Block>, CacheDB<EmptyDB>, ImportRun) {
            let c = config();
            let block = block_with(child, 300_000_000);
            let (made, final_db) = run_on_filed(&c, &block);
            (block, final_db, made)
        }

        fn run_on_filed(
            c: &N42EvmConfig,
            child: &RecoveredBlock<Block>,
        ) -> (ImportRun, CacheDB<EmptyDB>) {
            let mut txs = Vec::new();
            for from in 1..=12u64 {
                for nonce in 0..5u64 {
                    txs.push(transfer(
                        from,
                        nonce,
                        addr(100 + (from * 13 + nonce) % 60),
                        1_000_000_000_000_000 + nonce,
                    ));
                }
            }
            let (output, _) = import_on(c, &parent(), &block_with(&txs, 300_000_000))
                .expect("the parent imports");
            let filed = Arc::new(crate::ahead::FiledAccounts::of(&output.state, build_pool()));
            for (address, account) in &output.state.state {
                assert_eq!(
                    filed.get(address),
                    Some(&account.info),
                    "copied as the output left it"
                );
            }
            assert_eq!(
                filed.get(&addr(39)),
                None,
                "an account the block did not change"
            );
            let strayed = Arc::new(AtomicBool::new(false));
            let open = || {
                Some(crate::ahead::OverFiled::new(
                    Arc::clone(&filed),
                    parent(),
                    Arc::clone(&strayed),
                ))
            };
            let env = c.evm_env(child.header()).expect("env");
            let made = run_import_ahead(
                c,
                &env,
                &child.body().transactions,
                child.senders(),
                &open,
                &strayed,
            )
            .expect("the batches run");
            (made, after(parent(), &output.state))
        }

        fn import_with(
            block: &RecoveredBlock<Block>,
            db: &CacheDB<EmptyDB>,
            made: ImportRun,
        ) -> (Output, ImportStats) {
            let c = config();
            let env = c.evm_env(block.header()).expect("env");
            let ctx = c.context_for_block(block.sealed_block()).expect("ctx");
            import_transactions(
                &c,
                env,
                ctx,
                &block.body().transactions,
                block.senders(),
                db.clone(),
                &|| Some(db.clone()),
                Some(made),
            )
            .expect("the child imports")
        }

        fn child_txs() -> Vec<Tx> {
            // The parent's senders again (to its withdrawal recipients too),
            // accounts it created, and senders it did not touch.
            let mut child: Vec<Tx> = (1..=6u64)
                .map(|from| transfer(from, 5, addr(200 + from), 5))
                .collect();
            child.push(transfer(8, 5, addr(7), 9));
            child.push(transfer(7, 5, addr(FRESH), 9));
            child.extend((13..=20u64).map(|from| transfer(from, 0, addr(100 + from % 60), 7)));
            child
        }

        /// The child imported with the run made on its parent's filed
        /// accounts is the stock import on the parent's state.
        #[test]
        fn an_import_run_made_on_the_parents_filed_accounts_is_the_stock_import() {
            let (block, db, made) = filed_child(&child_txs());
            let (ours, stats) = import_with(&block, &db, made);
            assert_eq!(stats.ahead, Some(Ok(())), "adopted");
            assert_eq!(stats.restored_key, Some(restored_key(&config(), &block)));
            assert_eq!((stats.txs, stats.tail), (child_txs().len(), 0));
            assert_same(
                &ours,
                &stock_on(&config(), db, &block),
                "a child imported from a run made ahead",
            );
        }

        /// An adopted run leaves the block's serial tail to the block's own
        /// executor.
        #[test]
        fn an_import_run_made_ahead_is_followed_by_the_serial_tail() {
            let mut txs = child_txs();
            txs.push(tx(
                9,
                5,
                addr(STORE),
                0,
                100_000,
                Bytes::from(vec![7u8; 32]),
            ));
            let (block, db, made) = filed_child(&txs);
            let (ours, stats) = import_with(&block, &db, made);
            assert_eq!((stats.ahead, stats.tail), (Some(Ok(())), 1));
            assert_same(
                &ours,
                &stock_on(&config(), db, &block),
                "a tail after a run made ahead",
            );
        }

        /// Each condition that does not hold drops the run, and the block is
        /// imported as without it.
        #[test]
        fn an_import_run_that_does_not_fit_the_block_is_dropped() {
            let txs = child_txs();
            let check = |made: ImportRun, why: Rejected| {
                let block = block_with(&txs, 300_000_000);
                let (_, db) = run_on_filed(&config(), &block);
                let (ours, stats) = import_with(&block, &db, made);
                assert_eq!(stats.ahead, Some(Err(why)));
                assert_same(
                    &ours,
                    &stock_on(&config(), db, &block),
                    "after a dropped run",
                );
            };
            let made = || filed_child(&txs).2;
            // Another gas limit: another direct path.
            check(
                run_on_filed(&config(), &block_with(&txs, 299_000_000)).0,
                Rejected::Environment,
            );
            check(
                ImportRun {
                    strayed: true,
                    ..made()
                },
                Rejected::Strayed,
            );
            check(filed_child(&txs[1..]).2, Rejected::Candidates);
            let mut skipped = made();
            skipped.run.skipped.push(0);
            check(skipped, Rejected::Skipped);
            let mut delegated = made();
            delegated.run.phases.direct_delegated = 1;
            check(delegated, Rejected::NotDirect);
        }

        /// A run that reads storage, code or a block hash says so.
        #[test]
        fn a_stray_read_through_the_filed_accounts_is_noted() {
            use evm2::evm::Database as _;
            let read = |read: &dyn Fn(&mut crate::ahead::OverFiled<CacheDB<EmptyDB>>)| {
                let strayed = Arc::new(AtomicBool::new(false));
                let mut db =
                    crate::ahead::OverFiled::new(Arc::default(), parent(), Arc::clone(&strayed));
                read(&mut db);
                strayed.load(std::sync::atomic::Ordering::Relaxed)
            };
            assert!(!read(&|db| drop(db.get_account(&addr(1)))));
            assert!(read(&|db| drop(db.get_storage(&addr(1), &U256::ZERO))));
            assert!(read(&|db| drop(db.get_code_by_hash(&B256::ZERO))));
            assert!(read(&|db| drop(db.get_block_hash(&U256::ZERO))));
        }

        #[test]
        fn a_read_of_the_hidden_parent_hash_is_noted() {
            use evm2::evm::Database as _;
            let (_, made, _) = parent_block();
            let asked = Arc::new(AtomicBool::new(false));
            let mut db = OverDb::hiding(Arc::clone(made.shards_shared()), parent(), 4, Arc::clone(&asked));
            let _ = db.get_block_hash(&U256::from(3));
            assert!(!asked.load(std::sync::atomic::Ordering::Relaxed));
            let _ = db.get_block_hash(&U256::from(4));
            assert!(asked.load(std::sync::atomic::Ordering::Relaxed));
        }
    }
}
