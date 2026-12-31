//! Offline serial re-execution of a finished run's chain.
//!
//! Opens a stopped node's datadir read-only, starts from the run's genesis
//! allocation in memory, and executes every stored block in order through the
//! stock block executor (evm2's handler, no fast-transfer shortcut, no
//! batches, no sharded output, no execution cache). For each block it derives
//! the QMDB operations by the rule the root job uses
//! (`qmdb_state::gov5_block_operations`), applies them to the reference QMDB
//! tree (`QmdbCompatTree`, not the node's leaf tree), and compares the root,
//! the receipts root and the gas used with the stored header.
//!
//! Also checked per block (review 12-14): every sender recomputed from its
//! signature (ECDSA recovery or the 0x50 Ed25519 verify) against the stored
//! senders; the transactions root, withdrawals root, logs bloom and requests
//! hash recomputed; the parent link and the block hash. With
//! `N42_REEXEC_DEFERRED_DEPTH=d` (Profile 1: 1) the five execution fields of
//! block n (state root, receipts root, bloom, gas, requests hash) are
//! compared with header n+d instead of header n. A `from` above 1 executes
//! blocks 1..from-1 first without comparing them (warm-up), since the state
//! starts at genesis.
//!
//! usage: serial_reexec <datadir> <genesis.json> [from] [to]
//!
//! Prints one line per mismatch and a final summary line
//! `serial_reexec blocks=N txs=T mismatches=M first=.. last=.. root=..`
//! plus the load of the compared blocks: min / mean txs over all of them and
//! over the loaded ones. A loaded block carries at least
//! `N42_REEXEC_LOADED_MIN_TXS` transactions (default 1000). Exits 1 on any
//! mismatch, and 2 (a void proof) when fewer than `N42_REEXEC_MIN_LOADED`
//! (default 256) compared blocks are loaded: matching empty blocks proves
//! nothing about the leg's load.
//!
//! The last line counts the accounts each loaded block changed, from the
//! node's stored change rows (line G of the common load counts from a mean of
//! 0.85 accounts per transaction on). The rows must name exactly the accounts
//! the serial execution changed; the fee recipient is not counted. With
//! `N42_REEXEC_MIN_CHANGED=0.85` a lower mean, or no rows, exits 3.
//!
//! `N42_REEXEC_QUERIES=1000` also asks the node's history for that many
//! accounts: a uniform sample over every (loaded block, account it changed),
//! each asked for its balance and nonce before the block and compared with
//! the serial execution's. A wrong answer or an error exits 1, a sample
//! that is not full exits 4. `N42_REEXEC_QUERY_FAULT=1` asks one block too
//! late: a control, every answer must then be wrong.
//!
//! `N42_REEXEC_READ_BACK=20` replays nothing: it reads that many blocks, drawn
//! at random among the loaded ones, from the node's disk and derives each
//! one's transactions root from its transactions and its hash from its header.
//! A wrong one, or fewer loaded blocks than asked for, exits 1.
//! `N42_REEXEC_READ_BACK_FAULT=1` leaves out each block's last transaction: a
//! control, every block must then be wrong. With `N42_REEXEC_MIN_CHANGED` it
//! also counts the accounts changed in every loaded block from the stored
//! rows alone, as above but compared with no execution: exits 3 the same way.

use alloy_consensus::BlockHeader as _;
use alloy_genesis::Genesis;
use alloy_primitives::{Address, B256, U256};
use evm2::evm::{AccountInfo, CacheDB, EmptyDB};
use n42_execution::{N42EvmConfig, N42EvmFactory, restored_slots_env_key, restored_slots_for};
use n42_node::{N42Node, qmdb_state};
use reth_chainspec::ChainSpec;
use reth_evm::{
    ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_provider::{
    AccountReader, BlockBodyIndicesProvider, BlockHashReader, BlockNumReader, BlockReader,
    ChangeSetReader, HeaderProvider, StateProviderFactory, TransactionVariant,
    providers::{BlockchainProvider, ProviderFactoryBuilder, ReadOnlyConfig},
};
use std::{collections::BTreeSet, sync::Arc, time::Instant};

fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eyre::bail!("usage: serial_reexec <datadir> <genesis.json> [from] [to]");
    }
    let mut genesis: Genesis = serde_json::from_str(&std::fs::read_to_string(&args[2])?)?;
    if std::env::var_os("N42_REEXEC_READ_BACK").is_some() {
        // Nothing is executed: the allocation is not needed to read blocks.
        genesis.alloc.clear();
    }
    let chain_spec = Arc::new(ChainSpec::from_genesis(genesis.clone()));
    let runtime = reth_tasks::Runtime::test();
    let factory = ProviderFactoryBuilder::<N42Node>::default().open_read_only(
        chain_spec.clone(),
        ReadOnlyConfig::from_datadir(&args[1]),
        runtime,
    )?;
    let provider = factory.provider()?;
    let last = provider.last_block_number()?;
    if let Ok(count) = std::env::var("N42_REEXEC_READ_BACK") {
        let count: usize = count.parse()?;
        let least: u64 =
            std::env::var("N42_REEXEC_LOADED_MIN_TXS").map_or(Ok(1000), |v| v.parse())?;
        let fault = std::env::var("N42_REEXEC_READ_BACK_FAULT").is_ok_and(|v| v == "1");
        let mut loaded = Vec::new();
        for number in 1..=last {
            let body = provider
                .block_body_indices(number)?
                .ok_or_else(|| eyre::eyre!("block {number} has no body indices"))?;
            if body.tx_count >= least {
                loaded.push(number);
            }
        }
        let mut drawn: Vec<u64> =
            rand::seq::IndexedRandom::sample(loaded.as_slice(), &mut rand::rng(), count)
                .copied()
                .collect();
        drawn.sort_unstable();
        let (mut wrong, mut txs) = (0, 0);
        for &number in &drawn {
            let mut block = provider
                .block_by_number(number)?
                .ok_or_else(|| eyre::eyre!("block {number} has no stored body"))?;
            if fault {
                block.body.transactions.pop();
            }
            txs += block.body.transactions.len();
            let root =
                alloy_consensus::proofs::calculate_transaction_root(&block.body.transactions);
            let hash = block.header.hash_slow();
            if root != block.header.transactions_root()
                || provider.block_hash(number)? != Some(hash)
            {
                wrong += 1;
            }
        }
        println!(
            "read back: {} of {} loaded blocks drawn, {txs} transactions, {wrong} wrong; blocks {drawn:?}",
            drawn.len(),
            loaded.len()
        );
        if wrong > 0 || drawn.len() < count || count == 0 {
            std::process::exit(1);
        }
        let Ok(min_changed) = std::env::var("N42_REEXEC_MIN_CHANGED") else {
            std::process::exit(0);
        };
        let min_changed: f64 = min_changed.parse()?;
        let mut changed = Changed::default();
        for number in loaded {
            let stored: BTreeSet<Address> = provider
                .account_block_changeset(number)?
                .into_iter()
                .map(|row| row.address)
                .collect();
            if stored.is_empty() {
                changed.without_rows += 1;
                continue;
            }
            let missing = || eyre::eyre!("block {number} is not stored whole");
            let header = provider.header_by_number(number)?.ok_or_else(missing)?;
            let body = provider.block_body_indices(number)?.ok_or_else(missing)?;
            let fee = usize::from(stored.contains(&header.beneficiary()));
            changed.add((stored.len() - fee) as f64 / body.tx_count as f64);
        }
        println!(
            "changed accounts per tx, from the stored rows alone, over {} loaded blocks: mean {:.3} lowest {:.3}; {} without rows",
            changed.blocks,
            changed.mean(),
            changed.lowest,
            changed.without_rows
        );
        if changed.blocks == 0 || changed.without_rows > 0 || changed.mean() < min_changed {
            println!(
                "NOT LINE G: the mean must be {min_changed} at least, every block with its rows"
            );
            std::process::exit(3);
        }
        std::process::exit(0);
    }
    let from: u64 = args.get(3).map(|v| v.parse()).transpose()?.unwrap_or(1);
    let to: u64 = args
        .get(4)
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(last)
        .min(last);
    if from == 0 {
        eyre::bail!("from must be at least 1");
    }
    let depth: u64 = std::env::var("N42_REEXEC_DEFERRED_DEPTH").map_or(Ok(0), |v| v.parse())?;

    // Stock executor: the node's configuration without the fast-transfer path.
    let config = N42EvmConfig::with_evm_factory(
        chain_spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );

    // Genesis: execution state from the allocation, root tree from the same
    // allocation, both checked against the stored block zero.
    let mut tree = qmdb_state::gov5_qmdb_genesis_tree(&genesis)
        .map_err(|error| eyre::eyre!("genesis tree: {error}"))?;
    tree.reserve_slots(1 << 29);
    let genesis_header = provider
        .header_by_number(0)?
        .ok_or_else(|| eyre::eyre!("no block 0"))?;
    let genesis_root = B256::from(tree.root());
    if genesis_root != genesis_header.state_root() {
        eyre::bail!(
            "genesis alloc root {genesis_root} != stored block 0 root {}",
            genesis_header.state_root()
        );
    }
    let mut db = CacheDB::new(EmptyDB::default());
    for (address, account) in &genesis.alloc {
        let code = account.code.clone().map(evm2::bytecode::Bytecode::new_raw);
        let hash = code
            .as_ref()
            .map_or(alloy_primitives::KECCAK256_EMPTY, |c| c.hash_slow());
        db.insert_account_info(
            address,
            AccountInfo::new(account.balance, account.nonce.unwrap_or(0), hash, code),
        );
        for (slot, value) in account.storage.iter().flatten() {
            db.insert_account_storage(
                address,
                &U256::from_be_bytes(slot.0),
                &U256::from_be_bytes(value.0),
            );
        }
    }
    db.insert_block_hash(
        &U256::ZERO,
        &provider
            .block_hash(0)?
            .ok_or_else(|| eyre::eyre!("no hash 0"))?,
    );

    drop(provider);
    let started = Instant::now();
    let (mut blocks, mut txs, mut mismatches) = (0u64, 0u64, 0u64);
    let env_u64 = |name: &str, default: u64| -> eyre::Result<u64> {
        std::env::var(name).map_or(Ok(default), |v| Ok(v.parse()?))
    };
    let loaded_min_txs = env_u64("N42_REEXEC_LOADED_MIN_TXS", 1000)?;
    let min_loaded = env_u64("N42_REEXEC_MIN_LOADED", 256)?;
    let mut successful = 0u64;
    let (mut min_txs, mut loaded, mut loaded_txs, mut loaded_min) =
        (u64::MAX, 0u64, 0u64, u64::MAX);
    let min_changed: f64 =
        std::env::var("N42_REEXEC_MIN_CHANGED").map_or(Ok(0.0), |v| v.parse())?;
    let mut changed = Changed::default();
    let queries = env_u64("N42_REEXEC_QUERIES", 0)? as usize;
    let query_fault = env_u64("N42_REEXEC_QUERY_FAULT", 0)?;
    let mut sample = Sample::new(queries);
    let mut last_root = genesis_root;
    let mut pending: std::collections::VecDeque<(u64, Fields)> = Default::default();
    let mut parent_hash = {
        let provider = factory.provider()?;
        provider
            .block_hash(0)?
            .ok_or_else(|| eyre::eyre!("no hash 0"))?
    };
    let (mut senders_checked, mut warm_up) = (0u64, 0u64);
    for number in 1..=to {
        let compare = number >= from;
        // A fresh read transaction per block: MDBX times a read transaction
        // out after a few minutes, and a full run takes much longer.
        let provider = factory.provider()?;
        let block = provider
            .recovered_block(number.into(), TransactionVariant::WithHash)?
            .ok_or_else(|| eyre::eyre!("block {number} has no stored body"))?;
        let header = block.header();
        let mut bad = Vec::new();
        if compare {
            // Senders recomputed from the signatures, not read from the DB.
            use alloy_consensus::transaction::SignerRecoverable;
            use rayon::prelude::*;
            let recovered: Vec<Option<alloy_primitives::Address>> = block
                .body()
                .transactions
                .par_iter()
                .map(|tx| tx.recover_signer().ok())
                .collect();
            let wrong = recovered
                .iter()
                .zip(block.senders())
                .filter(|(signer, stored)| signer.as_ref() != Some(*stored))
                .count();
            senders_checked += recovered.len() as u64;
            if wrong > 0 {
                bad.push(format!("senders: {wrong} differ from the signatures"));
            }
            let tx_root =
                alloy_consensus::proofs::calculate_transaction_root(&block.body().transactions);
            if tx_root != header.transactions_root() {
                bad.push(format!(
                    "transactions_root serial={tx_root} header={}",
                    header.transactions_root()
                ));
            }
            if let Some(expected) = header.withdrawals_root() {
                // The header commits gov5's rewards root over the body's
                // withdrawals (B6), not Ethereum's withdrawals trie; the
                // encoding is shared code (n42-consensus gov5_rewards).
                let root = n42_consensus::gov5_native_rewards_root(
                    &n42_consensus::gov5_rewards::gov5_withdrawals_to_rewards(
                        block
                            .body()
                            .withdrawals
                            .as_ref()
                            .map_or(&[][..], |w| &w[..]),
                    ),
                );
                if root != expected {
                    bad.push(format!("withdrawals_root serial={root} header={expected}"));
                }
            }
            if header.parent_hash() != parent_hash {
                bad.push(format!(
                    "parent_hash header={} stored parent={parent_hash}",
                    header.parent_hash()
                ));
            }
            let hash =
                alloy_primitives::keccak256(alloy_rlp::encode(block.sealed_block().header()));
            if hash != block.hash() {
                bad.push(format!(
                    "block hash recomputed={hash} stored={}",
                    block.hash()
                ));
            }
        } else {
            warm_up += 1;
        }
        parent_hash = block.hash();
        let output = BasicBlockExecutor::new(config.clone(), &mut db)
            .execute(&block)
            .map_err(|error| eyre::eyre!("block {number}: execution failed: {error}"))?;
        let env = config
            .evm_env(header)
            .map_err(|error| eyre::eyre!("block {number}: env: {error}"))?;
        let restored = restored_slots_for(qmdb_state::gov5_restored_slots_key(
            block.sealed_block(),
            restored_slots_env_key(&env.block),
        ))
        .unwrap_or_default();
        let operations = qmdb_state::gov5_block_operations(
            &output.state,
            &restored,
            &*chain_spec,
            header.timestamp(),
        );
        let root = B256::from(
            tree.apply_sorted_ops(operations)
                .map_err(|error| eyre::eyre!("block {number}: operations: {error}"))?,
        );
        let fields = Fields {
            state_root: root,
            receipts_root: n42_consensus::gov5_native_receipts_root(&output.result.receipts),
            logs_bloom: alloy_primitives::logs_bloom(
                output
                    .result
                    .receipts
                    .iter()
                    .flat_map(|receipt| receipt.logs.iter()),
            ),
            gas_used: output.result.gas_used,
            requests_hash: output.result.requests.requests_hash(),
        };
        pending.push_back((number, fields));
        // The header that carries an executed block's fields: header n+depth.
        if depth == 0 || number > depth {
            let (executed, fields) = pending.pop_front().expect("pushed above");
            if executed >= from {
                fields.compare(header, &mut bad);
            }
        }
        if compare {
            let stored: BTreeSet<Address> = provider
                .account_block_changeset(number)?
                .into_iter()
                .map(|row| row.address)
                .collect();
            let serial: BTreeSet<Address> = output
                .state
                .state
                .iter()
                .filter(|(_, account)| account.info != account.original_info)
                .map(|(address, _)| *address)
                .collect();
            let count = block.body().transactions.len() as u64;
            if stored.is_empty() && !serial.is_empty() {
                changed.without_rows += 1;
            } else if stored != serial {
                bad.push(format!(
                    "changed accounts: {} stored, {} serial, {} not in both",
                    stored.len(),
                    serial.len(),
                    stored.symmetric_difference(&serial).count()
                ));
            }
            if count >= loaded_min_txs {
                for address in &serial {
                    sample.offer(|| Query {
                        block: number,
                        address: *address,
                        // What the account was before the block.
                        before: output.state.state[address]
                            .original_info
                            .as_ref()
                            .map(|info| (info.balance, info.nonce)),
                    });
                }
            }
            if count >= loaded_min_txs && !stored.is_empty() {
                let fee = usize::from(stored.contains(&header.beneficiary()));
                changed.add((stored.len() - fee) as f64 / count as f64);
            }
        }
        if compare && !bad.is_empty() {
            mismatches += 1;
            println!(
                "MISMATCH block {number} ({} txs): {}",
                block.body().transactions.len(),
                bad.join("; ")
            );
        }
        // Commit the block's changes to the in-memory state.
        for (address, account) in &output.state.state {
            match &account.info {
                Some(info) => {
                    let mut info = info.clone();
                    if let Some(code) = output.state.contracts.get(&info.code_hash) {
                        info.code = Some(code.clone());
                    }
                    if account.was_destroyed() {
                        db.remove_account_storage(address);
                    }
                    db.insert_account_info(address, info);
                    for (slot, value) in &account.storage {
                        db.insert_account_storage(address, slot, &value.present_value);
                    }
                }
                None => {
                    db.remove_account_storage(address);
                    db.cache.accounts.insert(*address, None);
                }
            }
        }
        db.insert_block_hash(&U256::from(number), &block.hash());
        if !compare {
            continue;
        }
        blocks += 1;
        let count = block.body().transactions.len() as u64;
        txs += count;
        successful += output.result.receipts.iter().filter(|r| r.success).count() as u64;
        min_txs = min_txs.min(count);
        if count >= loaded_min_txs {
            loaded += 1;
            loaded_txs += count;
            loaded_min = loaded_min.min(count);
        }
        last_root = root;
        if number % 50 == 0 {
            eprintln!(
                "block {number}/{to}: {txs} txs, {mismatches} mismatches, {:.0} s",
                started.elapsed().as_secs_f64()
            );
        }
    }
    println!(
        "serial_reexec blocks={blocks} txs={txs} mismatches={mismatches} first={from} last={to} root={last_root} seconds={:.0}",
        started.elapsed().as_secs_f64()
    );
    println!(
        "checks: senders recomputed {senders_checked}; deferred depth {depth} (execution fields of the \
         last {} blocks not compared: their carrying headers are past {to}); warm-up blocks {warm_up}",
        pending.len()
    );
    println!(
        "successful / included: {successful} / {txs}{}",
        if successful == txs {
            ""
        } else {
            " NOT ALL SUCCESSFUL"
        }
    );
    let mean = |sum: u64, n: u64| if n == 0 { 0.0 } else { sum as f64 / n as f64 };
    println!(
        "compared blocks: txs min {} mean {:.0}; loaded (>= {loaded_min_txs} txs) {loaded} blocks, \
         txs min {} mean {:.0}, {loaded_txs} txs",
        if blocks == 0 { 0 } else { min_txs },
        mean(txs, blocks),
        if loaded == 0 { 0 } else { loaded_min },
        mean(loaded_txs, loaded),
    );
    println!(
        "changed accounts per tx, from the stored rows, over {} loaded blocks: mean {:.3} lowest {:.3}; \
         blocks without rows {}",
        changed.blocks,
        changed.mean(),
        changed.lowest,
        changed.without_rows
    );
    // The node's own way to an old state, account history index included.
    let history = BlockchainProvider::new(factory.clone())?;
    let mut wrong = 0usize;
    for query in &sample.kept {
        // The state after block n-1 is the state before block n.
        let answer = history
            .history_by_block_number(query.block - 1 + query_fault)
            .and_then(|state| state.basic_account(&query.address));
        let answer = match answer {
            Ok(account) => Ok(account.map(|account| (account.balance, account.nonce))),
            Err(error) => Err(error.to_string()),
        };
        if answer != Ok(query.before) {
            wrong += 1;
            if wrong <= 10 {
                println!(
                    "WRONG HISTORY of {} before block {}: node {answer:?}, serial {:?}",
                    query.address, query.block, query.before
                );
            }
        }
    }
    if queries > 0 {
        println!(
            "history queries: {} asked of {} changed accounts, {wrong} wrong; blocks {:?}..{:?}{}",
            sample.kept.len(),
            sample.offered,
            sample.kept.iter().map(|query| query.block).min(),
            sample.kept.iter().map(|query| query.block).max(),
            if query_fault > 0 {
                " (CONTROL: asked too late)"
            } else {
                ""
            }
        );
    }
    if mismatches > 0 || wrong > 0 {
        std::process::exit(1);
    }
    if sample.kept.len() < queries {
        println!("VOID: fewer than {queries} history queries");
        std::process::exit(4);
    }
    if loaded < min_loaded {
        println!("VOID: {loaded} loaded blocks compared, fewer than {min_loaded}");
        std::process::exit(2);
    }
    if min_changed > 0.0 && (changed.without_rows > 0 || changed.mean() < min_changed) {
        println!("NOT LINE G: the mean must be {min_changed} at least, every block with its rows");
        std::process::exit(3);
    }
    Ok(())
}

/// One question to the node's history and the serial execution's answer.
struct Query {
    block: u64,
    address: Address,
    before: Option<(U256, u64)>,
}

/// A uniform sample of fixed size over all offered queries (reservoir), the
/// same for the same chain.
struct Sample {
    size: usize,
    offered: u64,
    random: u64,
    kept: Vec<Query>,
}

impl Sample {
    fn new(size: usize) -> Self {
        Self {
            size,
            offered: 0,
            random: 0x9e37_79b9_7f4a_7c15,
            kept: Vec::with_capacity(size),
        }
    }

    fn offer(&mut self, query: impl FnOnce() -> Query) {
        self.offered += 1;
        if self.kept.len() < self.size {
            self.kept.push(query());
        } else if self.size > 0 {
            // xorshift64
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            let at = (self.random % self.offered) as usize;
            if at < self.size {
                self.kept[at] = query();
            }
        }
    }
}

/// Accounts changed per transaction, over the loaded blocks.
#[derive(Default)]
struct Changed {
    blocks: u64,
    sum: f64,
    lowest: f64,
    without_rows: u64,
}

impl Changed {
    fn add(&mut self, ratio: f64) {
        self.lowest = if self.blocks == 0 {
            ratio
        } else {
            self.lowest.min(ratio)
        };
        self.blocks += 1;
        self.sum += ratio;
    }

    fn mean(&self) -> f64 {
        if self.blocks == 0 {
            0.0
        } else {
            self.sum / self.blocks as f64
        }
    }
}

/// The five execution fields a header carries for an executed block.
struct Fields {
    state_root: B256,
    receipts_root: B256,
    logs_bloom: alloy_primitives::Bloom,
    gas_used: u64,
    requests_hash: B256,
}

impl Fields {
    fn compare<H: alloy_consensus::BlockHeader>(&self, header: &H, bad: &mut Vec<String>) {
        if self.state_root != header.state_root() {
            bad.push(format!(
                "state_root serial={} header={}",
                self.state_root,
                header.state_root()
            ));
        }
        if self.receipts_root != header.receipts_root() {
            bad.push(format!(
                "receipts_root serial={} header={}",
                self.receipts_root,
                header.receipts_root()
            ));
        }
        if self.logs_bloom != header.logs_bloom() {
            bad.push("logs_bloom differs".to_string());
        }
        if self.gas_used != header.gas_used() {
            bad.push(format!(
                "gas_used serial={} header={}",
                self.gas_used,
                header.gas_used()
            ));
        }
        if let Some(expected) = header.requests_hash()
            && self.requests_hash != expected
        {
            bad.push(format!(
                "requests_hash serial={} header={expected}",
                self.requests_hash
            ));
        }
    }
}
