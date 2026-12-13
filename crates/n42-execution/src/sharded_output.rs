//! The leader's block output kept as the batches left it
//! (`N42_E1_SHARDED_OUTPUT=1`, REFACTOR-E1 rev 2; perf branch only).
//!
//! The parallel transfer batches each leave a bundle of the accounts they
//! changed. The merged path ([`crate::graft_fold::BatchMerger`]) enters
//! every one of them into one map on one thread as the batches finish, and
//! the executor's `finish` folds that map into the block's bundle: for a
//! full block, 340,000 accounts entered and folded on the builder's thread
//! before anything can read the block's state.
//!
//! Here nothing is moved:
//! - every batch keeps its own bundle ([`ShardPart`]), and splits its
//!   addresses by [`shard_of`] on its own thread;
//! - [`ShardedOutput::build`] makes, one task per shard, an index from each
//!   address to the batch that changed it, and for an address several
//!   batches changed (a conflict) the entry the merge would hold (every
//!   batch's change added onto the first one's) and the account the fold
//!   would make of it;
//! - [`ShardedBlock::new`] lays the executor's own changes (the residual:
//!   fees, withdrawals, system calls) and the touched accounts over the
//!   shards, as the fold and `add_touched` would.
//!
//! [`ShardedBlock::account`] then answers, for any address, exactly the
//! account the block's bundle holds ([`ShardedBlock::materialize`] makes
//! that bundle, by the merged path's own code, off the critical path), and
//! [`ShardedBlock::accounts`] lists them all for the QMDB operations.
//! Nothing here validates a block, and the refusals are the merged path's.

use crate::graft_fold::{self, BatchMerger, CheckedBundle, FoldRefused};
use alloy_primitives::{
    Address, B256, U256,
    map::{AddressMap, Entry},
};
use evm2::{
    block::bundle_state::{AccountRevert, BundleAccount, BundleState},
    bytecode::Bytecode,
    evm::AccountInfo,
};

/// How many shards the index has.
pub const SHARDS: usize = 16;

/// The index's mark for an address more than one batch changed.
const CONFLICT: u32 = u32::MAX;

/// Whether the leader keeps its block output sharded
/// (`N42_E1_SHARDED_OUTPUT=1`). Off by default.
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_E1_SHARDED_OUTPUT").is_ok_and(|v| v == "1"))
}

/// The shard of `address`: the top bits of a 64-bit mix of all its bytes.
/// Addresses made of a counter differ in their last bytes only; their top
/// bits alone would put them all in one shard.
#[inline]
pub fn shard_of(address: &Address) -> usize {
    let bytes = address.as_slice();
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"));
    let tail = u32::from_le_bytes(bytes[16..20].try_into().expect("four bytes")) as u64;
    let mut x = word(0) ^ word(8).rotate_left(21) ^ tail.rotate_left(42);
    // splitmix64's finalizer.
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 60) as usize & (SHARDS - 1)
}

/// `N42_MATERIALIZE_PARALLEL=1` (off by default): a sharded block's bundle
/// takes the batches' merge from the shards' index, one task per shard,
/// instead of merging the batches' bundles one after another
/// ([`ShardedOutput::merged_batches`]). The bundle is the same.
pub fn materialize_parallel() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_MATERIALIZE_PARALLEL").is_ok_and(|v| v == "1"))
}

/// One batch's checked bundle with its addresses split by shard, made on
/// the batch's own thread.
#[derive(Debug)]
pub struct ShardPart {
    bundle: BundleState,
    by_shard: Vec<Vec<Address>>,
}

impl ShardPart {
    /// Splits `bundle`'s addresses by shard.
    pub fn new(bundle: CheckedBundle) -> Self {
        let bundle = bundle.into_inner();
        let mut by_shard: Vec<Vec<Address>> = (0..SHARDS)
            .map(|_| Vec::with_capacity(bundle.state.len() / SHARDS * 5 / 4 + 4))
            .collect();
        for address in bundle.state.keys() {
            by_shard[shard_of(address)].push(*address);
        }
        Self { bundle, by_shard }
    }

    /// Accounts the batch changed.
    pub fn len(&self) -> usize {
        self.bundle.state.len()
    }

    /// Whether the batch changed nothing.
    pub fn is_empty(&self) -> bool {
        self.bundle.state.is_empty()
    }
}

/// An account more than one batch changed.
#[derive(Debug, Clone)]
struct Conflict {
    /// The entry the merge holds: the first batch's, with every later
    /// batch's change added into its info.
    merged: BundleAccount,
    /// Whether one of the batches debited it.
    debited: bool,
    /// The account the fold makes of it when the executor did not change it
    /// too: one transition from the parent's value to the sum; `None` when
    /// that transition has no revert (the fold leaves it out).
    folded: Option<BundleAccount>,
}

#[derive(Debug, Default)]
struct Shard {
    index: AddressMap<u32>,
    conflicts: AddressMap<Conflict>,
}

/// The batches' bundles, indexed by shard. Readable as the merge
/// ([`Self::merged`]); not yet the block's state.
#[derive(Debug)]
pub struct ShardedOutput {
    parts: Vec<ShardPart>,
    shards: Vec<Shard>,
    /// Distinct accounts the batches changed.
    len: usize,
    conflicts: usize,
}

impl ShardedOutput {
    /// Indexes the batches' parts, one task per shard on the current rayon
    /// pool, with the merge's refusals ([`BatchMerger::add`]). The batches
    /// are taken in their order in `parts`, whatever order they finished in.
    pub fn build(parts: Vec<ShardPart>) -> Result<Self, FoldRefused> {
        use rayon::prelude::*;
        if parts.len() >= CONFLICT as usize {
            return Err(FoldRefused::Reverts(Address::ZERO));
        }
        let shards = (0..SHARDS)
            .into_par_iter()
            .map(|shard| index_shard(&parts, shard))
            .collect::<Result<Vec<_>, _>>()?;
        let len = shards.iter().map(|s| s.index.len()).sum();
        let conflicts = shards.iter().map(|s| s.conflicts.len()).sum();
        Ok(Self {
            parts,
            shards,
            len,
            conflicts,
        })
    }

    /// Distinct accounts the batches changed.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the batches changed nothing.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Accounts more than one batch changed.
    pub fn conflicts(&self) -> usize {
        self.conflicts
    }

    /// The entry the merge holds for `address`, if the batches changed it.
    pub fn merged(&self, address: &Address) -> Option<&BundleAccount> {
        let shard = &self.shards[shard_of(address)];
        match *shard.index.get(address)? {
            CONFLICT => shard.conflicts.get(address).map(|c| &c.merged),
            batch => self.parts[batch as usize].bundle.state.get(address),
        }
    }

    /// The merge of the batches, as [`BatchMerger`] over their bundles in
    /// batch order makes it, from the shards' index: each account's entry
    /// copied one task per shard on the current rayon pool, then entered in
    /// one map, and every batch's revert sets copied in batch order.
    pub fn merged_batches(&self) -> graft_fold::MergedBatches {
        use rayon::prelude::*;
        let parts = &self.parts;
        type ShardMerge = (Vec<(Address, BundleAccount)>, Vec<(Address, bool)>);
        let lists: Vec<ShardMerge> = self
            .shards
            .par_iter()
            .map(|shard| {
                let mut accounts = Vec::with_capacity(shard.index.len());
                for (address, &batch) in &shard.index {
                    let account = match batch {
                        CONFLICT => &shard.conflicts[address].merged,
                        batch => &parts[batch as usize].bundle.state[address],
                    };
                    accounts.push((*address, account.clone()));
                }
                let shared = shard.conflicts.iter().map(|(address, c)| (*address, c.debited)).collect();
                (accounts, shared)
            })
            .collect();
        let reverts: Vec<Vec<Vec<(Address, AccountRevert)>>> =
            parts.par_iter().map(|part| part.bundle.reverts.iter().cloned().collect()).collect();
        let mut state = AddressMap::with_capacity_and_hasher(self.len + 64, Default::default());
        let mut shared = AddressMap::default();
        for (accounts, conflicts) in lists {
            state.extend(accounts);
            shared.extend(conflicts);
        }
        graft_fold::MergedBatches::assemble(state, shared, reverts.into_iter().flatten().collect())
    }

    /// The block's account for `address` if the executor changes nothing
    /// of it: what [`ShardedBlock::account`] answers for an address the
    /// executor did not change.
    pub fn account(&self, address: &Address) -> Option<&BundleAccount> {
        self.folded(address).flatten()
    }

    /// Every account the batches leave in the block, but those `skip`
    /// names, in no order, gathered one task per shard on the current rayon
    /// pool: the shards' part of [`ShardedBlock::accounts`].
    pub fn accounts_except(
        &self,
        skip: &(dyn Fn(&Address) -> bool + Sync),
    ) -> Vec<Vec<(&Address, &BundleAccount)>> {
        use rayon::prelude::*;
        let parts = &self.parts;
        self.shards
            .par_iter()
            .map(|shard| {
                let mut out = Vec::with_capacity(shard.index.len());
                for (address, &batch) in &shard.index {
                    if skip(address) {
                        continue;
                    }
                    let account = match batch {
                        CONFLICT => shard.conflicts.get(address).and_then(|c| c.folded.as_ref()),
                        batch => parts[batch as usize].bundle.state.get(address),
                    };
                    if let Some(account) = account {
                        out.push((address, account));
                    }
                }
                out
            })
            .collect()
    }

    /// Whether the batches changed `address` (whatever the fold leaves of
    /// it).
    pub fn holds(&self, address: &Address) -> bool {
        self.shards[shard_of(address)].index.contains_key(address)
    }

    /// The account the fold leaves for `address` when the executor did not
    /// change it: `Some(None)` when the fold leaves it out, `None` when the
    /// batches did not change it.
    fn folded(&self, address: &Address) -> Option<Option<&BundleAccount>> {
        let shard = &self.shards[shard_of(address)];
        match *shard.index.get(address)? {
            CONFLICT => shard.conflicts.get(address).map(|c| c.folded.as_ref()),
            batch => self.parts[batch as usize]
                .bundle
                .state
                .get(address)
                .map(Some),
        }
    }
}

/// One shard's index, over the batches in order.
fn index_shard(parts: &[ShardPart], shard: usize) -> Result<Shard, FoldRefused> {
    let total = parts.iter().map(|p| p.by_shard[shard].len()).sum();
    let mut out = Shard {
        index: AddressMap::with_capacity_and_hasher(total, Default::default()),
        ..Default::default()
    };
    for (batch, part) in parts.iter().enumerate() {
        for address in &part.by_shard[shard] {
            let account = &part.bundle.state[address];
            match out.index.entry(*address) {
                Entry::Vacant(entry) => {
                    entry.insert(batch as u32);
                }
                Entry::Occupied(mut entry) => {
                    let held = *entry.get();
                    if held != CONFLICT {
                        let first = &parts[held as usize].bundle.state[address];
                        let (Some(info), original) =
                            (first.info.as_ref(), first.original_info.as_ref())
                        else {
                            return graft_fold::refuse(FoldRefused::Destroyed(*address));
                        };
                        let debited = graft_fold::debits(original, info);
                        out.conflicts.insert(
                            *address,
                            Conflict {
                                merged: first.clone(),
                                debited,
                                folded: None,
                            },
                        );
                        entry.insert(CONFLICT);
                    }
                    let conflict = out.conflicts.get_mut(address).expect("entered above");
                    add_change(
                        address,
                        &mut conflict.merged,
                        &mut conflict.debited,
                        account,
                    )?;
                }
            }
        }
    }
    for conflict in out.conflicts.values_mut() {
        let Some(info) = conflict.merged.info.clone() else {
            continue;
        };
        let (account, revert) = graft_fold::transition(conflict.merged.original_info.clone(), info);
        conflict.folded = revert.is_some().then_some(account);
    }
    Ok(out)
}

/// [`BatchMerger::add`]'s rule for one account another batch changed too.
fn add_change(
    address: &Address,
    merged: &mut BundleAccount,
    shared: &mut bool,
    account: &BundleAccount,
) -> Result<(), FoldRefused> {
    if merged.original_info != account.original_info {
        return graft_fold::refuse(FoldRefused::Originals(*address));
    }
    let (Some(info), Some(held)) = (account.info.as_ref(), merged.info.as_mut()) else {
        return graft_fold::refuse(FoldRefused::Destroyed(*address));
    };
    let debited = graft_fold::debits(account.original_info.as_ref(), info);
    if *shared && debited {
        return graft_fold::refuse(FoldRefused::TwoDebits(*address));
    }
    let (balance, nonce) = merged
        .original_info
        .as_ref()
        .map_or((U256::ZERO, 0), |o| (o.balance, o.nonce));
    let added = if info.balance >= balance {
        held.balance.checked_add(info.balance - balance)
    } else {
        held.balance.checked_sub(balance - info.balance)
    };
    let bumped = info
        .nonce
        .checked_sub(nonce)
        .and_then(|by| held.nonce.checked_add(by));
    let (Some(added), Some(bumped)) = (added, bumped) else {
        return graft_fold::refuse(FoldRefused::Arithmetic(*address));
    };
    held.balance = added;
    held.nonce = bumped;
    *shared |= debited;
    Ok(())
}

/// A block's state as the sharded batches plus the executor's own changes:
/// what the block's bundle would hold, without the bundle.
#[derive(Debug)]
pub struct ShardedBlock {
    shards: std::sync::Arc<ShardedOutput>,
    /// The block's account for every address the executor changed or a
    /// transfer touched (`None`: left out of the block's bundle). Wins over
    /// the shards.
    patch: AddressMap<Option<BundleAccount>>,
    /// The executor's own bundle, before any fold.
    residual: BundleState,
    /// The accounts the transfers touched and left unchanged, first wins.
    touched: Vec<(Address, AccountInfo)>,
}

impl ShardedBlock {
    /// The block's state from the batches' `shards`, the executor's own
    /// `residual` bundle and the accounts the transfers `touched` (empty
    /// when the block's root does not count them). Refused as the fold
    /// refuses: an account the executor changed that it did not read at its
    /// post-batch value ([`FoldRefused::Stale`]).
    pub fn new(
        shards: impl Into<std::sync::Arc<ShardedOutput>>,
        residual: BundleState,
        touched: Vec<(Address, AccountInfo)>,
    ) -> Result<Self, FoldRefused> {
        let shards = shards.into();
        for (address, serial) in &residual.state {
            if let Some(m) = shards.merged(address)
                && serial.original_info != m.info
            {
                return graft_fold::refuse(FoldRefused::Stale(*address));
            }
        }
        let mut patch: AddressMap<Option<BundleAccount>> = AddressMap::default();
        for (address, serial) in &residual.state {
            let account = match shards.merged(address) {
                Some(batch) => {
                    let (account, revert) =
                        graft_fold::sequential(batch.original_info.clone(), serial.clone());
                    revert.is_some().then_some(account)
                }
                None => Some(serial.clone()),
            };
            patch.insert(*address, account);
        }
        let mut block = Self {
            shards,
            patch,
            residual,
            touched: Vec::new(),
        };
        // `add_touched`: an account the block's bundle lacks, entered as
        // loaded then changed.
        let mut seen = alloy_primitives::map::AddressHashSet::default();
        let mut kept = Vec::with_capacity(touched.len());
        for (address, info) in touched {
            if !seen.insert(address) {
                continue;
            }
            if block.account(&address).is_none() {
                let status = evm2::block::bundle_state::AccountStatus::Loaded
                    .on_changed(info.nonce == 0 && info.is_empty_code_hash());
                block.patch.insert(
                    address,
                    Some(BundleAccount::new(
                        Some(info.clone()),
                        Some(info.clone()),
                        Default::default(),
                        status,
                    )),
                );
            }
            kept.push((address, info));
        }
        block.touched = kept;
        Ok(block)
    }

    /// The block's account for `address`, exactly as the block's bundle
    /// holds it; `None` when the bundle has none.
    pub fn account(&self, address: &Address) -> Option<&BundleAccount> {
        if let Some(account) = self.patch.get(address) {
            return account.as_ref();
        }
        self.shards.folded(address).flatten()
    }

    /// [`BundleState::storage`] on the block's bundle.
    pub fn storage(&self, address: &Address, slot: U256) -> Option<U256> {
        self.account(address)
            .and_then(|account| account.storage_slot(slot))
    }

    /// [`BundleState::bytecode`] on the block's bundle: the batches deploy
    /// none.
    pub fn bytecode(&self, hash: &B256) -> Option<Bytecode> {
        self.residual.contracts.get(hash).cloned()
    }

    /// The batches' part of the block, as the batches left it.
    pub fn shards(&self) -> &ShardedOutput {
        &self.shards
    }

    /// [`Self::shards`], shared: the very output the block was made from.
    pub fn shards_shared(&self) -> &std::sync::Arc<ShardedOutput> {
        &self.shards
    }

    /// The accounts the executor's changes or the touched transfers decide,
    /// winning over the shards (`None`: left out of the block's bundle).
    pub fn patched(&self) -> impl Iterator<Item = (&Address, Option<&BundleAccount>)> {
        self.patch.iter().map(|(address, account)| (address, account.as_ref()))
    }

    /// Accounts in the block's bundle, about.
    pub fn len(&self) -> usize {
        self.shards.len() + self.patch.len()
    }

    /// Whether the block changed nothing.
    pub fn is_empty(&self) -> bool {
        self.shards.is_empty() && self.patch.is_empty()
    }

    /// Accounts more than one batch changed.
    pub fn conflicts(&self) -> usize {
        self.shards.conflicts()
    }

    /// Every account in the block's bundle, in no order, gathered one task
    /// per shard on the current rayon pool.
    pub fn accounts(&self) -> Vec<(&Address, &BundleAccount)> {
        let mut lists = self.shards.accounts_except(&|address| self.patch.contains_key(address));
        lists.push(
            self.patch
                .iter()
                .filter_map(|(address, account)| Some((address, account.as_ref()?)))
                .collect(),
        );
        let total = lists.iter().map(Vec::len).sum();
        let mut all = Vec::with_capacity(total);
        for list in lists {
            all.extend(list);
        }
        all
    }

    /// The block's bundle, made by the merged path's own code from copies of
    /// the batches' bundles: [`BatchMerger`] over them in batch order, the
    /// fold into the residual and the touched accounts. Off the critical
    /// path; the result is the bundle `finish` would have returned.
    pub fn materialize(&self) -> Result<BundleState, FoldRefused> {
        self.materialize_timed().map(|(block, _)| block)
    }

    /// [`Self::materialize`], with its stages' wall times in microseconds:
    /// the batches cloned and added, the merge's finish, the residual
    /// cloned and folded into, the touched accounts added.
    pub fn materialize_timed(&self) -> Result<(BundleState, [u64; 4]), FoldRefused> {
        let micros = |at: std::time::Instant| at.elapsed().as_micros() as u64;
        let at = std::time::Instant::now();
        let (merged, added, finished) = if materialize_parallel() {
            let merged = self.shards.merged_batches();
            (merged, micros(at), 0)
        } else {
            let capacity = self.shards.parts.iter().map(ShardPart::len).sum::<usize>() + 64;
            let mut merger = BatchMerger::with_capacity(capacity);
            for part in &self.shards.parts {
                merger.add(CheckedBundle::checked(part.bundle.clone()))?;
            }
            let added = micros(at);
            let at = std::time::Instant::now();
            let merged = merger.finish();
            (merged, added, micros(at))
        };
        let at = std::time::Instant::now();
        let mut block = self.residual.clone();
        graft_fold::fold_into(&mut block, merged)?;
        let folded = micros(at);
        let at = std::time::Instant::now();
        crate::restored_slots::add_touched_list(&mut block, &self.touched);
        Ok((block, [added, finished, folded, micros(at)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graft_fold::merge_batches;
    use alloy_primitives::{Bytes, keccak256};
    use evm2::block::bundle_state::{AccountInfoRevert, AccountRevert, AccountStatus, StorageSlot};

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo::new(
            U256::from(balance),
            nonce,
            alloy_primitives::KECCAK256_EMPTY,
            None,
        )
    }

    fn spread(n: u64) -> Address {
        Address::from_slice(&keccak256(n.to_be_bytes())[..20])
    }

    fn put(
        bundle: &mut BundleState,
        address: Address,
        original: Option<AccountInfo>,
        now: Option<AccountInfo>,
        status: AccountStatus,
    ) {
        let account = BundleAccount {
            info: now,
            original_info: original.clone(),
            storage: Default::default(),
            status,
        };
        bundle.state_size += account.size_hint();
        bundle.state.insert(address, account);
        if bundle.reverts.is_empty() {
            bundle.reverts.push(Vec::new());
        }
        bundle.reverts[0].push((
            address,
            AccountRevert {
                account: match original {
                    Some(o) => AccountInfoRevert::RevertTo(o),
                    None => AccountInfoRevert::DeleteIt,
                },
                storage: Default::default(),
                previous_status: AccountStatus::Loaded,
                wipe_storage: false,
            },
        ));
    }

    const BATCHES: u64 = 6;

    fn sender(batch: u64, j: u64) -> Address {
        spread(1_000_000 + batch * 1_000 + j)
    }

    /// One batch: its own senders debited, recipients several batches
    /// credit (one in 97 created by the batches), and credits to the first
    /// senders of the next batch, which that batch debits: accounts changed
    /// by several batches, one of them debiting, on every shard.
    fn batch(b: u64) -> BundleState {
        let mut bundle = BundleState::default();
        for j in 0..300u64 {
            put(
                &mut bundle,
                sender(b, j),
                Some(info(1_000_000, 5)),
                Some(info(1_000_000 - 21_000 * (j % 3 + 1), 5 + j % 3 + 1)),
                AccountStatus::Changed,
            );
        }
        for k in 0..2_000u64 {
            let key = k * 3 % 1_500 + if k % 2 == 0 { 0 } else { 100_000 + b * 10_000 };
            let x = spread(key);
            if bundle.state.contains_key(&x) {
                continue;
            }
            let (original, now) = if key % 97 == 0 {
                (None, info(b + 1, 0))
            } else {
                (Some(info(1_000, 2)), info(1_000 + b + 1, 2))
            };
            put(&mut bundle, x, original, Some(now), AccountStatus::Changed);
        }
        let next = (b + 1) % BATCHES;
        for j in 0..20u64 {
            put(
                &mut bundle,
                sender(next, j),
                Some(info(1_000_000, 5)),
                Some(info(1_000_000 + 7, 5)),
                AccountStatus::Changed,
            );
        }
        bundle
    }

    fn sharded() -> ShardedOutput {
        let parts = (0..BATCHES)
            .map(|b| ShardPart::new(CheckedBundle::new(batch(b)).expect("checks")))
            .collect();
        ShardedOutput::build(parts).expect("indexes")
    }

    /// The executor's own changes: a beneficiary it created, accounts several
    /// batches changed and accounts one batch changed, read at their
    /// post-batch values and changed again, an account the batches created
    /// taken back to absence, and a system contract with code and storage.
    fn residual(merged: &crate::graft_fold::MergedBatches) -> (BundleState, Vec<Address>) {
        let mut serial = BundleState::default();
        let mut picked = Vec::new();
        put(
            &mut serial,
            spread(9_999_999),
            None,
            Some(info(5, 0)),
            AccountStatus::InMemoryChange,
        );
        picked.push(spread(9_999_999));
        let shared = sender(1, 3);
        let lone = sender(2, 250);
        let created = (0..1_500u64)
            .find(|k| k % 97 == 0 && k % 3 == 0)
            .map(spread)
            .expect("a created one");
        for (address, destroy) in [(shared, false), (lone, false), (created, true)] {
            let held = merged.get(&address).cloned().expect("a batch account");
            let mut later = held.clone();
            later.balance -= U256::from(1u64);
            let (now, status) = if destroy {
                (None, AccountStatus::Destroyed)
            } else {
                (Some(later), AccountStatus::Changed)
            };
            put(&mut serial, address, Some(held), now, status);
            picked.push(address);
        }
        let contract = spread(8_888_888);
        let code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]));
        let code_info = AccountInfo::new(U256::from(1u64), 1, code.hash_slow(), None);
        put(
            &mut serial,
            contract,
            Some(code_info.clone()),
            Some(code_info),
            AccountStatus::Changed,
        );
        let account = serial.state.get_mut(&contract).expect("put");
        account.storage.insert(
            U256::from(1u64),
            StorageSlot::new_changed(U256::from(2u64), U256::from(3u64)),
        );
        serial.contracts.insert(code.hash_slow(), code);
        picked.push(contract);
        (serial, picked)
    }

    /// The readers against the merged path, account by account: every
    /// account of the block's bundle, the accounts the fold leaves out, the
    /// touched ones, storage and code; and the bundle made off the path
    /// equals the merged path's, byte for byte.
    #[test]
    fn the_sharded_readers_equal_the_merged_bundle() {
        let merged = merge_batches((0..BATCHES).map(batch).collect()).expect("mergeable");
        let (serial, picked) = residual(&merged);
        let shards = sharded();
        assert_eq!(shards.len(), merged.len());
        assert!(
            shards.conflicts() >= 200,
            "{} conflicts",
            shards.conflicts()
        );
        // Conflicts on every shard, debited ones among them.
        let with_conflicts = shards
            .shards
            .iter()
            .filter(|s| !s.conflicts.is_empty())
            .count();
        assert_eq!(with_conflicts, SHARDS);
        assert!(
            shards
                .shards
                .iter()
                .flat_map(|s| s.conflicts.values())
                .any(|c| c.debited)
        );
        for address in merged.addresses() {
            assert_eq!(
                shards.merged(address).and_then(|m| m.info.as_ref()),
                merged.get(address),
                "{address}"
            );
        }
        // Touched: one the bundle lacks (twice: the first wins), and one a
        // batch changed (the bundle has it already).
        let untouched = spread(7_777_777);
        let touched = vec![
            (untouched, info(9, 1)),
            (sender(0, 0), info(1, 1)),
            (untouched, info(10, 1)),
        ];

        let mut reference = serial.clone();
        crate::graft_fold::fold_into(&mut reference, merged).expect("folds");
        crate::restored_slots::add_touched_list(&mut reference, &touched);

        let block = ShardedBlock::new(shards, serial, touched).expect("not stale");
        let materialized = block.materialize().expect("folds");
        assert_eq!(materialized, reference);
        assert_eq!(materialized.state_size, reference.state_size);
        assert_eq!(materialized.reverts_size, reference.reverts_size);

        for (address, account) in &reference.state {
            assert_eq!(block.account(address), Some(account), "{address}");
        }
        let created = picked[3];
        assert!(!reference.state.contains_key(&created));
        assert_eq!(block.account(&created), None);
        assert_eq!(block.account(&spread(123_456_789)), None);
        let mut listed: Vec<(Address, BundleAccount)> = block
            .accounts()
            .into_iter()
            .map(|(a, b)| (*a, b.clone()))
            .collect();
        listed.sort_by_key(|(a, _)| *a);
        let mut want: Vec<(Address, BundleAccount)> = reference
            .state
            .iter()
            .map(|(a, b)| (*a, b.clone()))
            .collect();
        want.sort_by_key(|(a, _)| *a);
        assert_eq!(listed, want);
        for address in picked
            .iter()
            .chain([&untouched, &sender(0, 0), &spread(42)])
        {
            for slot in [U256::from(1u64), U256::from(2u64)] {
                assert_eq!(
                    block.storage(address, slot),
                    reference.storage(address, slot),
                    "{address} {slot}"
                );
            }
        }
        for hash in reference.contracts.keys().chain([&B256::ZERO]) {
            assert_eq!(block.bytecode(hash), reference.bytecode(hash));
        }
    }

    /// The merge taken from the shards' index equals the merge of the
    /// batches' bundles one after another: every account, the shared ones
    /// with their debits, and the one sorted revert set; and the bundle
    /// folded from it equals the one folded from the merge.
    #[test]
    fn the_merge_from_the_shards_equals_the_batches_merged_in_order() {
        let merged = merge_batches((0..BATCHES).map(batch).collect()).expect("mergeable");
        let shards = sharded();
        assert!(shards.conflicts() >= 200, "{} conflicts", shards.conflicts());
        let from_shards = shards.merged_batches();
        assert_eq!(from_shards, merged);
        let (serial, _) = residual(&merged);
        let mut want = serial.clone();
        crate::graft_fold::fold_into(&mut want, merged).expect("folds");
        let mut ours = serial;
        crate::graft_fold::fold_into(&mut ours, from_shards).expect("folds");
        assert_eq!(ours, want);
        assert_eq!(ours.state_size, want.state_size);
        assert_eq!(ours.reverts_size, want.reverts_size);
    }

    /// The executor reading a batch account at another value than the
    /// batches left: refused, as the fold refuses it.
    #[test]
    fn a_stale_read_is_refused_as_the_fold_refuses_it() {
        let merged = merge_batches((0..BATCHES).map(batch).collect()).expect("mergeable");
        let mut stale = BundleState::default();
        put(
            &mut stale,
            sender(1, 3),
            Some(info(1, 0)),
            Some(info(2, 0)),
            AccountStatus::Changed,
        );
        let mut reference = stale.clone();
        let want = crate::graft_fold::fold_into(&mut reference, merged).expect_err("stale");
        assert_eq!(
            ShardedBlock::new(sharded(), stale, Vec::new()).expect_err("stale"),
            want
        );
    }

    /// Two batches debiting one account: refused, as the merge refuses it.
    #[test]
    fn two_debits_are_refused_as_the_merge_refuses_them() {
        let debit = |b: u64| {
            let mut bundle = batch(b);
            put(
                &mut bundle,
                sender(9, 0),
                Some(info(1_000_000, 5)),
                Some(info(1_000, 6)),
                AccountStatus::Changed,
            );
            bundle
        };
        let want = merge_batches(vec![debit(0), debit(1)]).expect_err("two debits");
        let parts = [0, 1]
            .map(|b| ShardPart::new(CheckedBundle::new(debit(b)).expect("checks")))
            .into();
        assert_eq!(ShardedOutput::build(parts).expect_err("two debits"), want);
    }

    /// The mix spreads counter-made addresses over every shard.
    #[test]
    fn counter_addresses_spread_over_the_shards() {
        let mut counts = [0usize; SHARDS];
        for n in 0..160_000u64 {
            let mut bytes = [0u8; 20];
            bytes[12..].copy_from_slice(&(0x1000_0000 + n).to_be_bytes());
            counts[shard_of(&Address::from(bytes))] += 1;
        }
        for count in counts {
            assert!((9_000..11_000).contains(&count), "{counts:?}");
        }
    }
}
