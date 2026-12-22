//! Perf branch (`N42_EXECUTE_AHEAD=1`, off by default; the node decides
//! when): a block's parallel run made ahead of its build, on its parent's
//! batches, while the parent is still finishing.
//!
//! Once a parent's batches have run, their sharded output is final: the
//! parent's state is that output with the parent executor's own changes
//! laid over it (`ShardedBlock`'s patch: the beneficiary's fees, the
//! withdrawals, the system calls, accounts touched and left unchanged).
//! A child's run that reads the parent through [`OverDb`] over the shards
//! alone sees the parent's final state for every account the patch does not
//! name. [`check_run`] adopts such a run only when
//! - every candidate was applied by the direct path (no evm2 run, so the
//!   environment matters only through the direct path's own fields, which
//!   the caller compares), none was skipped (a refused transfer's reads
//!   leave no trace in the output), and
//! - no account the run changed or touched is in the parent's patch.
//!
//! Then every account the run read is one it changed or touched, none of
//! them is in the patch, and the run read each exactly as a run on the
//! parent's final state would: the two runs are the same.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use alloy_primitives::{Address, B256, U256, map::AddressMap};
use evm2::{
    block::bundle_state::{BundleAccount, BundleState},
    bytecode::Bytecode,
    evm::{AccountInfo, Database},
};

use crate::sharded_output::{ShardedBlock, ShardedOutput};

/// Accounts laid over a state: a parent's batches or its whole block.
pub trait Accounts: Send + Sync {
    /// The account as the layer holds it; `None` when the layer has none.
    fn account_of(&self, address: &Address) -> Option<&BundleAccount>;
}

impl Accounts for ShardedOutput {
    fn account_of(&self, address: &Address) -> Option<&BundleAccount> {
        self.account(address)
    }
}

impl Accounts for ShardedBlock {
    fn account_of(&self, address: &Address) -> Option<&BundleAccount> {
        self.account(address)
    }
}

/// `inner` with `accounts` laid over it: what a child of the block reads.
/// A block hash at `hidden` (the parent's number, whose hash is not known
/// ahead) is answered from `inner` and noted in `asked_hidden`; a run that
/// asked for it is not adopted.
pub struct OverDb<A, D> {
    accounts: Arc<A>,
    inner: D,
    hidden: Option<u64>,
    asked_hidden: Arc<AtomicBool>,
}

impl<A, D> OverDb<A, D> {
    /// `accounts` over `inner`, every block hash answered by `inner`.
    pub fn new(accounts: Arc<A>, inner: D) -> Self {
        Self {
            accounts,
            inner,
            hidden: None,
            asked_hidden: Arc::default(),
        }
    }

    /// `accounts` over `inner`; a read of block `hidden`'s hash is noted in
    /// `asked`.
    pub fn hiding(accounts: Arc<A>, inner: D, hidden: u64, asked: Arc<AtomicBool>) -> Self {
        Self {
            accounts,
            inner,
            hidden: Some(hidden),
            asked_hidden: asked,
        }
    }
}

impl<A: Accounts, D: Database> Database for OverDb<A, D> {
    type Error = D::Error;

    fn is_fatal(error: &Self::Error) -> bool {
        D::is_fatal(error)
    }

    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        match self.accounts.account_of(address) {
            Some(account) => Ok(account.info.clone()),
            None => self.inner.get_account(address),
        }
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        self.inner.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, index: &U256) -> Result<U256, Self::Error> {
        match self
            .accounts
            .account_of(address)
            .and_then(|account| account.storage_slot(*index))
        {
            Some(value) => Ok(value),
            None => self.inner.get_storage(address, index),
        }
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
        if self
            .hidden
            .is_some_and(|hidden| U256::from(hidden) == *number)
        {
            self.asked_hidden.store(true, Ordering::Relaxed);
        }
        self.inner.get_block_hash(number)
    }
}

/// The accounts of an imported block's output, copied for its child's run
/// (`N42_IMPORT_AHEAD=1`): the output itself goes to the engine by value.
/// Storage and code are not copied; [`OverFiled`] notes a run that asks for
/// them.
#[derive(Debug, Default)]
pub struct FiledAccounts {
    /// Split by the address's last byte. `None`: the block left no account.
    shards: Vec<AddressMap<Option<AccountInfo>>>,
}

const FILED_SHARDS: usize = 16;

fn filed_shard(address: &Address) -> usize {
    usize::from(address.0[19]) % FILED_SHARDS
}

impl FiledAccounts {
    /// The accounts `state` changed, as it left them, copied on `pool`.
    pub fn of(state: &BundleState, pool: &rayon::ThreadPool) -> Self {
        use rayon::prelude::*;
        let accounts: Vec<(usize, &Address, &BundleAccount)> = state
            .state
            .iter()
            .map(|(address, account)| (filed_shard(address), address, account))
            .collect();
        let shards = pool.install(|| {
            (0..FILED_SHARDS)
                .into_par_iter()
                .map(|shard| {
                    let mut held = AddressMap::default();
                    held.reserve(accounts.len() / FILED_SHARDS * 5 / 4);
                    held.extend(
                        accounts
                            .iter()
                            .filter(|(of, ..)| *of == shard)
                            .map(|(_, address, account)| (**address, account.info.clone())),
                    );
                    held
                })
                .collect()
        });
        Self { shards }
    }

    /// The account the block left at `address`, when it changed it.
    pub fn get(&self, address: &Address) -> Option<&Option<AccountInfo>> {
        self.shards.get(filed_shard(address))?.get(address)
    }
}

/// What a child of a block reads: the block's accounts over the state of the
/// block's parent. Any read of storage, code or a block hash is noted in
/// `strayed`: those are not the block's here, and a run that made one is not
/// adopted.
pub struct OverFiled<D> {
    filed: Arc<FiledAccounts>,
    inner: D,
    strayed: Arc<AtomicBool>,
}

impl<D> OverFiled<D> {
    /// `filed` over `inner`, the state of the filed block's parent.
    pub fn new(filed: Arc<FiledAccounts>, inner: D, strayed: Arc<AtomicBool>) -> Self {
        Self {
            filed,
            inner,
            strayed,
        }
    }
}

impl<D: Database> Database for OverFiled<D> {
    type Error = D::Error;

    fn is_fatal(error: &Self::Error) -> bool {
        D::is_fatal(error)
    }

    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        match self.filed.get(address) {
            Some(account) => Ok(account.clone()),
            None => self.inner.get_account(address),
        }
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        self.strayed.store(true, Ordering::Relaxed);
        self.inner.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, index: &U256) -> Result<U256, Self::Error> {
        self.strayed.store(true, Ordering::Relaxed);
        self.inner.get_storage(address, index)
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
        self.strayed.store(true, Ordering::Relaxed);
        self.inner.get_block_hash(number)
    }
}

/// Why a run made ahead was not adopted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// The run refused the block (`Refused`) or was not sharded.
    Refused,
    /// A candidate was skipped.
    Skipped,
    /// A candidate ran on evm2, or not every candidate was applied directly.
    NotDirect,
    /// The run changed or touched an account the parent's finish decides.
    Patched(Address),
    /// The run read the hash of the parent, unknown when it ran.
    BlockHash,
    /// The block's direct path is not the one the run took.
    Environment,
    /// The block has another number of candidates.
    Candidates,
    /// The run read storage, code or a block hash through [`OverFiled`].
    Strayed,
}

impl Rejected {
    /// A short label for logs and counters.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Skipped => "skipped",
            Self::NotDirect => "not-direct",
            Self::Patched(_) => "patch",
            Self::BlockHash => "block-hash",
            Self::Environment => "env",
            Self::Candidates => "cands",
            Self::Strayed => "strayed",
        }
    }
}

/// Whether every one of `run`'s `candidates` was applied by the direct path.
pub(crate) fn check_direct<C: reth_evm::ConfigureEvm>(
    run: &crate::parallel_build::ParallelRun<C>,
    candidates: usize,
) -> Result<(), Rejected> {
    if !run.skipped.is_empty() {
        return Err(Rejected::Skipped);
    }
    if run.phases.direct_delegated != 0
        || run.phases.direct_hits != candidates as u64
        || run.executed.len() != candidates
    {
        return Err(Rejected::NotDirect);
    }
    Ok(())
}

/// Whether `run`, made ahead over the parent's shards for `candidates`
/// candidates, is the run the child would make on the parent's final state,
/// whose finish laid `patched` over those shards (see the module notes).
/// The caller has checked that the parent is the block made from those
/// shards and that the direct path's environment is the child's.
pub fn check_run<C: reth_evm::ConfigureEvm>(
    run: &crate::parallel_build::ParallelRun<C>,
    candidates: usize,
    patched: impl IntoIterator<Item = Address>,
    asked_hidden: bool,
) -> Result<(), Rejected> {
    if asked_hidden {
        return Err(Rejected::BlockHash);
    }
    let Some(sharded) = run.sharded.as_ref() else {
        return Err(Rejected::Refused);
    };
    check_direct(run, candidates)?;
    let touched: alloy_primitives::map::AddressHashSet =
        run.touched.iter().map(|(address, _)| *address).collect();
    for address in patched {
        if sharded.holds(&address) || touched.contains(&address) {
            return Err(Rejected::Patched(address));
        }
    }
    Ok(())
}
