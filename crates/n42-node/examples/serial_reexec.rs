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

use alloy_consensus::BlockHeader as _;
use alloy_genesis::Genesis;
use alloy_primitives::{B256, U256};
use evm2::evm::{AccountInfo, CacheDB, EmptyDB};
use n42_execution::{N42EvmConfig, N42EvmFactory, restored_slots_env_key, restored_slots_for};
use n42_node::{N42Node, qmdb_state};
use reth_chainspec::ChainSpec;
use reth_evm::{
    ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_provider::{
    BlockHashReader, BlockNumReader, BlockReader, HeaderProvider, TransactionVariant,
    providers::{ProviderFactoryBuilder, ReadOnlyConfig},
};
use std::{sync::Arc, time::Instant};

fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eyre::bail!("usage: serial_reexec <datadir> <genesis.json> [from] [to]");
    }
    let genesis: Genesis = serde_json::from_str(&std::fs::read_to_string(&args[2])?)?;
    let chain_spec = Arc::new(ChainSpec::from_genesis(genesis.clone()));
    let runtime = reth_tasks::Runtime::test();
    let factory = ProviderFactoryBuilder::<N42Node>::default().open_read_only(
        chain_spec.clone(),
        ReadOnlyConfig::from_datadir(&args[1]),
        runtime,
    )?;
    let provider = factory.provider()?;
    let last = provider.last_block_number()?;
    let from: u64 = args.get(3).map(|v| v.parse()).transpose()?.unwrap_or(1);
    let to: u64 = args
        .get(4)
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(last)
        .min(last);
    if from != 1 {
        eyre::bail!("the in-memory state starts at genesis: from must be 1");
    }

    // Stock executor: the node's configuration without the fast-transfer path.
    let config = N42EvmConfig::with_evm_factory(
        chain_spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );

    // Genesis: execution state from the allocation, root tree from the same
    // allocation, both checked against the stored block zero.
    let mut tree = qmdb_state::gov5_qmdb_genesis_tree(&genesis)
        .map_err(|error| eyre::eyre!("genesis tree: {error}"))?;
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
    let (mut min_txs, mut loaded, mut loaded_txs, mut loaded_min) =
        (u64::MAX, 0u64, 0u64, u64::MAX);
    let mut last_root = genesis_root;
    for number in from..=to {
        // A fresh read transaction per block: MDBX times a read transaction
        // out after a few minutes, and a full run takes much longer.
        let provider = factory.provider()?;
        let block = provider
            .recovered_block(number.into(), TransactionVariant::WithHash)?
            .ok_or_else(|| eyre::eyre!("block {number} has no stored body"))?;
        let header = block.header();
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
        let receipts_root = n42_consensus::gov5_native_receipts_root(&output.result.receipts);
        let gas = output.result.gas_used;
        let mut bad = Vec::new();
        if root != header.state_root() {
            bad.push(format!(
                "state_root serial={root} header={}",
                header.state_root()
            ));
        }
        if receipts_root != header.receipts_root() {
            bad.push(format!(
                "receipts_root serial={receipts_root} header={}",
                header.receipts_root()
            ));
        }
        if gas != header.gas_used() {
            bad.push(format!(
                "gas_used serial={gas} header={}",
                header.gas_used()
            ));
        }
        if !bad.is_empty() {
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
        blocks += 1;
        let count = block.body().transactions.len() as u64;
        txs += count;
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
    let mean = |sum: u64, n: u64| if n == 0 { 0.0 } else { sum as f64 / n as f64 };
    println!(
        "compared blocks: txs min {} mean {:.0}; loaded (>= {loaded_min_txs} txs) {loaded} blocks, \
         txs min {} mean {:.0}, {loaded_txs} txs",
        if blocks == 0 { 0 } else { min_txs },
        mean(txs, blocks),
        if loaded == 0 { 0 } else { loaded_min },
        mean(loaded_txs, loaded),
    );
    if mismatches > 0 {
        std::process::exit(1);
    }
    if loaded < min_loaded {
        println!("VOID: {loaded} loaded blocks compared, fewer than {min_loaded}");
        std::process::exit(2);
    }
    Ok(())
}
