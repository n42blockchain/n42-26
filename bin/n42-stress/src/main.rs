//! N42 High-Performance TPS Stress Test v10
//!
//! v10 improvements over v9:
//! - `--burst N` mode: pre-sign N txs, then send at the configured maximum rate
//! - Smaller batch size default (500) for faster HTTP round trips
//! - HTTP/1.1 forced (avoids HTTP/2 single-connection multiplexing bottleneck)
//! - Higher per-RPC concurrency (32 inflight batches vs 4 pipeline depth)
//! - Real-time block TPS monitoring during high-rate send runs
//! - Default accounts increased to 5000
//!
//! v9 features retained:
//! - Pipelined signing and sending for --step mode
//! - Pre-sign save/load for binary tx files
//! - Backpressure monitoring

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use clap::{Parser, ValueEnum};
use eyre::Result;
use rayon::prelude::*;
use std::collections::HashSet;
use std::hint::black_box;
use std::io::{BufReader, BufWriter, Read as IoRead, Write as IoWrite};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tiny_keccak::{Hasher, Keccak};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

#[derive(Parser)]
#[command(name = "n42-stress")]
struct Cli {
    /// Target TPS (0 = unlimited)
    #[arg(long, default_value = "2000")]
    target_tps: u64,

    /// Test duration in seconds
    #[arg(long, default_value = "60")]
    duration: u64,

    /// Number of sender accounts
    #[arg(long, default_value = "5000")]
    accounts: usize,

    /// JSON address array of passive recipients, disjoint from the sender accounts.
    #[arg(long)]
    recipients_file: Option<String>,

    /// Sign offline against an explicitly supplied fresh genesis (zero nonces only).
    #[arg(
        long,
        requires = "presign_save",
        requires = "recipients_file",
        conflicts_with = "presign_load"
    )]
    presign_genesis: Option<String>,

    /// Batch size for JSON-RPC batch requests
    #[arg(long, default_value = "500")]
    batch_size: usize,

    /// Number of accounts per batch (multi-account mixing)
    #[arg(long, default_value = "100")]
    accounts_per_batch: usize,

    /// Max concurrent HTTP requests across all RPC endpoints
    #[arg(long, default_value = "1024")]
    concurrency: usize,

    /// Percentage of contract-call txs (0-100, simulates ERC-20 transfers)
    #[arg(long, default_value = "0")]
    erc20_ratio: u8,

    /// Step mode: auto-increase TPS to find max
    #[arg(long)]
    step: bool,

    /// Burst mode: pre-sign N txs, then send at the configured maximum rate.
    /// Optimal for measuring node throughput ceiling.
    /// Example: --burst 5000000 signs 5M txs then sends as fast as possible.
    #[arg(long, visible_alias = "blast", default_value = "0")]
    burst: u64,

    /// Pre-fill mode: warm the tx pool before measurement starts.
    /// Value = number of txs to pre-send (e.g., 10000).
    #[arg(long, default_value = "0")]
    prefill: u64,

    /// Pool backpressure: pause sending when pool_pending exceeds this
    #[arg(long, default_value = "200000")]
    max_pool: u64,

    /// Pool resume threshold: resume sending when pool_pending drops below this
    #[arg(long, default_value = "100000")]
    resume_pool: u64,

    /// Pre-sign mode: sign N transactions into memory first, then send at high rate.
    /// Removes signing from the hot path for maximum submission rate.
    /// Example: --presign 3000000 signs 3M txs, then sends in 30s = 100K TPS submission.
    #[arg(long, default_value = "0")]
    presign: u64,

    /// Save pre-signed transactions to binary file for reuse.
    /// Usage: --presign-save txdata.bin --presign 5000000 --accounts 5000
    /// Syncs chain nonces unless --presign-genesis explicitly selects fresh offline signing.
    #[arg(long)]
    presign_save: Option<String>,

    /// Load pre-signed transactions from binary file and send at high rate.
    /// Usage: --presign-load txdata.bin
    /// Skips all signing — pure I/O send for maximum injection rate.
    #[arg(long)]
    presign_load: Option<String>,

    /// Wave mode: submit exactly <cap> txs, wait for block, repeat.
    /// Keeps pool_pending ≈ cap, preventing pool overload.
    /// Usage: --wave 48000 --presign-load txdata.bin
    #[arg(long, default_value = "0")]
    wave: u64,

    /// Synchronized TCP ingest mode for --wave tests.
    /// auto preserves the old behavior. per-node-continuous keeps feeding each
    /// ingest endpoint for the full duration and does not wait for pool drain.
    #[arg(long, value_enum, default_value = "auto")]
    sync_ingest_mode: SyncIngestMode,

    /// Binary TCP ingest endpoints (comma-separated host:port).
    /// Uses a local high-throughput submission path instead of JSON-RPC.
    /// Usage: --ingest 127.0.0.1:19900,127.0.0.1:19901,... --presign-load txdata.bin
    #[arg(long, visible_alias = "inject")]
    ingest: Option<String>,

    /// TCP ingest pacer: begin slowing down once pool_pending exceeds this.
    #[arg(long, default_value = "60000")]
    ingest_soft_resume: u64,

    /// TCP ingest pacer: target per-node pending ceiling before aggressive delay.
    #[arg(long, default_value = "72000")]
    ingest_soft_target: u64,

    /// TCP ingest pacer: near-gate threshold used to avoid the server hard stop.
    #[arg(long, default_value = "84000")]
    ingest_hard_target: u64,

    /// TCP ingest pacer: hard cap applied after endpoint spread. Keep default for
    /// 48K tests; raise it for higher-cap experiments when the server window is larger.
    #[arg(long, default_value = "89000")]
    ingest_hard_cap: u64,

    /// TCP ingest pacer: distribute target thresholds across endpoints to reduce lockstep gating.
    #[arg(long, default_value = "6000")]
    ingest_target_spread: u64,

    /// TCP ingest pacer: when non-zero, poll txpool_status and wait for the pool window to reopen.
    #[arg(long, default_value = "0")]
    ingest_pool_poll_ms: u64,

    /// RPC endpoints (comma-separated)
    #[arg(
        long,
        default_value = "http://127.0.0.1:18545,http://127.0.0.1:18546,http://127.0.0.1:18547,http://127.0.0.1:18548,http://127.0.0.1:18549,http://127.0.0.1:18550,http://127.0.0.1:18551"
    )]
    rpc: String,

    /// Offline benchmark for a compressed one-signature-per-sender batch transfer lane.
    #[arg(long)]
    batch_transfer_bench: bool,

    /// Number of sender batches in --batch-transfer-bench.
    #[arg(long, default_value = "512")]
    batch_transfer_senders: usize,

    /// Transfers per sender batch in --batch-transfer-bench.
    #[arg(long, default_value = "10000")]
    batch_transfer_per_sender: usize,

    /// Number of timed decode/apply iterations in --batch-transfer-bench.
    #[arg(long, default_value = "3")]
    batch_transfer_iters: usize,

    /// Number of per-tx ecrecover samples used for baseline estimation.
    #[arg(long, default_value = "100000")]
    batch_transfer_recover_samples: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum SyncIngestMode {
    Auto,
    PerNodeDrain,
    PerNodeContinuous,
    GlobalWave,
}

fn chain_id() -> u64 {
    static CHAIN_ID: OnceLock<u64> = OnceLock::new();
    *CHAIN_ID.get_or_init(|| {
        std::env::var("N42_CHAIN_ID")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4242)
    })
}
const TRANSFER_GAS: u64 = 21_000;
// The stress storage-burner does 2 cold SSTOREs to fresh slots (per-caller
// counter + timestamp): 21k intrinsic + 2×22.1k SSTORE_SET + cold SLOAD + KECCAK
// ≈ 67.5k. The old 65k limit was BELOW this, so every contract call ran out of
// gas and reverted — the writes were rolled back, "contract-heavy" runs actually
// measured all-OOG reverts (gas_used pinned to the limit, storage_changes=0).
// 100k gives headroom so the calls succeed and actually exercise storage.
const CONTRACT_CALL_GAS: u64 = 100_000;
const MAX_FEE_PER_GAS: u128 = 2_000_000_000;
const MAX_PRIORITY_FEE: u128 = 1_000_000_000;
const TRANSFER_VALUE: u128 = 1_000_000_000_000;
/// Pre-deployed stress contract address (must match n42-chainspec STRESS_CONTRACT_ADDRESS)
const STRESS_CONTRACT: Address = {
    let mut addr = [0u8; 20];
    addr[18] = 0xC0;
    addr[19] = 0x42;
    Address::new(addr)
};

struct Stats {
    sent: AtomicU64,
    rpc_errors: AtomicU64,
    http_errors: AtomicU64,
    start_block: AtomicU64,
    rpc_latency_ns: AtomicU64,
    rpc_latency_count: AtomicU64,
    sign_time_ns: AtomicU64,
    sign_count: AtomicU64,
    backpressure_pauses: AtomicU64,
    backpressure_ms: AtomicU64,
    nonce_resyncs: AtomicU64,
}

impl Stats {
    fn new() -> Self {
        Self {
            sent: AtomicU64::new(0),
            rpc_errors: AtomicU64::new(0),
            http_errors: AtomicU64::new(0),
            start_block: AtomicU64::new(0),
            rpc_latency_ns: AtomicU64::new(0),
            rpc_latency_count: AtomicU64::new(0),
            sign_time_ns: AtomicU64::new(0),
            sign_count: AtomicU64::new(0),
            backpressure_pauses: AtomicU64::new(0),
            backpressure_ms: AtomicU64::new(0),
            nonce_resyncs: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.sent.store(0, Ordering::Relaxed);
        self.rpc_errors.store(0, Ordering::Relaxed);
        self.http_errors.store(0, Ordering::Relaxed);
        self.rpc_latency_ns.store(0, Ordering::Relaxed);
        self.rpc_latency_count.store(0, Ordering::Relaxed);
        self.sign_time_ns.store(0, Ordering::Relaxed);
        self.sign_count.store(0, Ordering::Relaxed);
        self.backpressure_pauses.store(0, Ordering::Relaxed);
        self.backpressure_ms.store(0, Ordering::Relaxed);
        self.nonce_resyncs.store(0, Ordering::Relaxed);
    }

    fn avg_rpc_latency_ms(&self) -> f64 {
        let count = self.rpc_latency_count.load(Ordering::Relaxed);
        if count == 0 {
            return 0.0;
        }
        (self.rpc_latency_ns.load(Ordering::Relaxed) as f64 / count as f64) / 1_000_000.0
    }

    fn avg_sign_us(&self) -> f64 {
        let count = self.sign_count.load(Ordering::Relaxed);
        if count == 0 {
            return 0.0;
        }
        (self.sign_time_ns.load(Ordering::Relaxed) as f64 / count as f64) / 1000.0
    }
}

struct TestAccount {
    signer: PrivateKeySigner,
    address: Address,
    nonce: AtomicU64,
    rpc_idx: usize,
    recipient_offset: usize,
    recipient_stride: usize,
}

fn derive_private_key(index: usize) -> [u8; 32] {
    let seed = format!("n42-test-key-{}", index);
    let mut hasher = Keccak::v256();
    hasher.update(seed.as_bytes());
    let mut output = [0u8; 32];
    hasher.finalize(&mut output);
    output
}

fn create_accounts(count: usize, num_rpcs: usize) -> Vec<Arc<TestAccount>> {
    (0..count)
        .map(|i| {
            let pk = derive_private_key(i);
            let signer = PrivateKeySigner::from_bytes(&pk.into()).expect("valid key");
            let address = signer.address();
            Arc::new(TestAccount {
                signer,
                address,
                nonce: AtomicU64::new(0),
                rpc_idx: i % num_rpcs,
                recipient_offset: 0,
                recipient_stride: 1,
            })
        })
        .collect()
}

// Use global sender coordinates, even when the caller supplies an RPC-local subset.
fn recipient_index(account: &TestAccount, nonce: u64, count: usize) -> usize {
    ((u128::from(nonce) * account.recipient_stride as u128 + account.recipient_offset as u128)
        % count as u128) as usize
}

fn configure_recipients(accounts: &mut [Arc<TestAccount>], targets: &[Address]) -> Result<()> {
    eyre::ensure!(!accounts.is_empty(), "at least one sender is required");
    eyre::ensure!(
        !targets.is_empty() && targets.len() <= 1_000_000,
        "recipient count must be 1..=1000000"
    );
    let senders: HashSet<_> = accounts.iter().map(|a| a.address).collect();
    let mut seen = HashSet::with_capacity(targets.len());
    for target in targets {
        eyre::ensure!(
            !senders.contains(target),
            "recipient overlaps sender: {target}"
        );
        eyre::ensure!(seen.insert(*target), "duplicate recipient: {target}");
    }
    let stride = accounts.len();
    for (offset, account) in accounts.iter_mut().enumerate() {
        let account = Arc::get_mut(account)
            .ok_or_else(|| eyre::eyre!("configure recipients before sharing accounts"))?;
        account.recipient_offset = offset;
        account.recipient_stride = stride;
    }
    Ok(())
}

// Round-robin publication exposes every sender before advancing to its next nonce.
// This matters for long files: account-major order can otherwise put thousands
// of consecutive transactions from just a few accounts into the first block.
fn interleave_senders<T>(groups: Vec<Vec<T>>) -> Vec<T> {
    let capacity = groups.iter().map(Vec::len).sum();
    let mut active: std::collections::VecDeque<_> = groups
        .into_iter()
        .map(Vec::into_iter)
        .filter(|g| g.len() > 0)
        .collect();
    let mut output = Vec::with_capacity(capacity);
    while let Some(mut group) = active.pop_front() {
        output.push(group.next().expect("nonempty sender group"));
        if group.len() > 0 {
            active.push_back(group);
        }
    }
    output
}

fn independent_recipient_order(accounts: &[Arc<TestAccount>]) -> bool {
    accounts.iter().any(|a| a.recipient_stride > 1)
}

fn signing_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(16);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("n42-presign-{i}"))
            .build()
            .expect("bounded signing pool")
    })
}

fn reserve_nonces(account: &TestAccount, count: usize) -> Result<u64> {
    account
        .nonce
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |nonce| {
            nonce.checked_add(count as u64)
        })
        .map_err(|_| eyre::eyre!("nonce range overflows for {}", account.address))
}

fn sign_transaction(
    account: &TestAccount,
    targets: &[Address],
    nonce: u64,
    contract: bool,
) -> Vec<u8> {
    let tx = TxEip1559 {
        chain_id: chain_id(),
        nonce,
        gas_limit: if contract {
            CONTRACT_CALL_GAS
        } else {
            TRANSFER_GAS
        },
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: MAX_PRIORITY_FEE,
        to: TxKind::Call(if contract {
            STRESS_CONTRACT
        } else {
            targets[recipient_index(account, nonce, targets.len())]
        }),
        value: if contract {
            U256::ZERO
        } else {
            U256::from(TRANSFER_VALUE)
        },
        input: Bytes::new(),
        access_list: Default::default(),
    };
    let sig = account
        .signer
        .sign_hash_sync(&tx.signature_hash())
        .expect("sign");
    let mut buf = Vec::with_capacity(128);
    tx.into_signed(sig).encode_2718(&mut buf);
    buf
}

// Offline signing is deliberately limited to a fresh, funded transfer-only genesis.
// This validates signing inputs, not whether any running chain is still at genesis.
fn validate_presign_genesis(
    path: &str,
    accounts: &[Arc<TestAccount>],
    targets: &[Address],
    total: u64,
    erc20_ratio: u8,
) -> Result<()> {
    eyre::ensure!(
        erc20_ratio == 0,
        "offline genesis signing supports plain transfers only"
    );
    let raw = std::fs::read(path)?;
    let genesis: serde_json::Value = serde_json::from_slice(&raw)?;
    eyre::ensure!(
        genesis["config"]["chainId"].as_u64() == Some(chain_id()),
        "genesis chain ID does not match N42_CHAIN_ID"
    );
    let alloc = genesis["alloc"]
        .as_object()
        .ok_or_else(|| eyre::eyre!("missing genesis alloc"))?;
    let parse_quantity = |value: &serde_json::Value| -> Result<U256> {
        if let Some(n) = value.as_u64() {
            return Ok(U256::from(n));
        }
        let text = value
            .as_str()
            .ok_or_else(|| eyre::eyre!("invalid genesis quantity"))?;
        Ok(if let Some(hex) = text.strip_prefix("0x") {
            U256::from_str_radix(hex, 16)?
        } else {
            U256::from_str_radix(text, 10)?
        })
    };
    let mut entries = std::collections::HashMap::with_capacity(alloc.len());
    for (key, value) in alloc {
        eyre::ensure!(
            entries.insert(key.parse::<Address>()?, value).is_none(),
            "duplicate genesis address"
        );
    }
    for (index, address) in accounts
        .iter()
        .map(|a| a.address)
        .chain(targets.iter().copied())
        .enumerate()
    {
        let entry = entries
            .get(&address)
            .ok_or_else(|| eyre::eyre!("account missing from genesis: {address}"))?;
        let nonce = entry
            .get("nonce")
            .map(parse_quantity)
            .transpose()?
            .unwrap_or_default();
        eyre::ensure!(
            nonce.is_zero(),
            "offline signing requires zero genesis nonces: {address}"
        );
        eyre::ensure!(
            entry.get("code").is_none_or(|v| v.as_str() == Some("0x")),
            "genesis account has code: {address}"
        );
        let balance = parse_quantity(&entry["balance"])?;
        eyre::ensure!(!balance.is_zero(), "genesis account is empty: {address}");
        if index < accounts.len() {
            let count = total / accounts.len() as u64
                + u64::from((index as u64) < total % accounts.len() as u64);
            let budget = U256::from(count)
                * U256::from(TRANSFER_VALUE + u128::from(TRANSFER_GAS) * MAX_FEE_PER_GAS);
            eyre::ensure!(
                balance >= budget,
                "genesis sender cannot fund requested transactions: {address}"
            );
        }
    }
    tracing::info!(genesis = path, genesis_blake3 = %blake3::hash(&raw), total, "Offline signing: fresh genesis nonces only; running-chain state has not been checked");
    Ok(())
}

const BATCH_TRANSFER_RECORD_BYTES: usize = 12;
const BATCH_TRANSFER_HEADER_BYTES: usize = 8 + 4 + 65;
const BATCH_TRANSFER_DOMAIN: &[u8] = b"N42_BATCH_TRANSFER_V0";

fn batch_transfer_prehash(
    chain_id: u64,
    block_number: u64,
    start_nonce: u64,
    count: u32,
    records: &[u8],
) -> B256 {
    let records_hash = blake3::hash(records);
    let mut hasher = blake3::Hasher::new();
    hasher.update(BATCH_TRANSFER_DOMAIN);
    hasher.update(&chain_id.to_le_bytes());
    hasher.update(&block_number.to_le_bytes());
    hasher.update(&start_nonce.to_le_bytes());
    hasher.update(&count.to_le_bytes());
    hasher.update(records_hash.as_bytes());
    B256::from_slice(hasher.finalize().as_bytes())
}

fn push_batch_transfer_records(buf: &mut Vec<u8>, sender_idx: usize, transfers: usize) {
    for i in 0..transfers {
        let recipient_index = ((sender_idx * transfers + i) as u32).wrapping_mul(2_654_435_761);
        let amount = TRANSFER_VALUE as u64;
        buf.extend_from_slice(&recipient_index.to_le_bytes());
        buf.extend_from_slice(&amount.to_le_bytes());
    }
}

fn sample_signed_transfer_size(account: &TestAccount, targets: &[Address], samples: usize) -> f64 {
    let mut total = 0usize;
    for i in 0..samples.max(1) {
        let tx = TxEip1559 {
            chain_id: chain_id(),
            nonce: i as u64,
            gas_limit: TRANSFER_GAS,
            max_fee_per_gas: MAX_FEE_PER_GAS,
            max_priority_fee_per_gas: MAX_PRIORITY_FEE,
            to: TxKind::Call(targets[i % targets.len()]),
            value: U256::from(TRANSFER_VALUE),
            input: Bytes::new(),
            access_list: Default::default(),
        };
        let sig_hash = tx.signature_hash();
        let sig = account.signer.sign_hash_sync(&sig_hash).expect("sign");
        let signed = tx.into_signed(sig);
        let mut encoded = Vec::with_capacity(128);
        signed.encode_2718(&mut encoded);
        total += encoded.len();
    }
    total as f64 / samples.max(1) as f64
}

fn keccak_hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Keccak::v256();
    hasher.update(bytes);
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    out
}

fn run_batch_transfer_bench(
    senders: usize,
    transfers_per_sender: usize,
    iters: usize,
    recover_samples: usize,
) -> Result<()> {
    let senders = senders.max(1);
    let transfers_per_sender = transfers_per_sender.max(1);
    let iters = iters.max(1);
    let total_transfers = senders.saturating_mul(transfers_per_sender);
    let accounts = create_accounts(senders.max(1024), 1);
    let targets: Vec<Address> = accounts.iter().map(|a| a.address).collect();
    let baseline_samples = 1024.min(total_transfers).max(1);
    let avg_rlp_transfer_bytes =
        sample_signed_transfer_size(&accounts[0], &targets, baseline_samples);

    tracing::info!(
        senders,
        transfers_per_sender,
        total_transfers,
        record_bytes = BATCH_TRANSFER_RECORD_BYTES,
        batch_header_bytes = BATCH_TRANSFER_HEADER_BYTES,
        "BATCH_TRANSFER_BENCH: start"
    );

    let build_start = Instant::now();
    let mut encoded = Vec::with_capacity(
        4 + senders
            * (BATCH_TRANSFER_HEADER_BYTES + transfers_per_sender * BATCH_TRANSFER_RECORD_BYTES),
    );
    encoded.extend_from_slice(&(senders as u32).to_le_bytes());
    let mut signed_batches: Vec<(B256, Signature, Address)> = Vec::with_capacity(senders);

    for (sender_idx, account) in accounts.iter().take(senders).enumerate() {
        let start_nonce = sender_idx as u64 * transfers_per_sender as u64;
        let count = transfers_per_sender as u32;
        let records_start = encoded.len() + BATCH_TRANSFER_HEADER_BYTES;
        let header_pos = encoded.len();
        encoded.extend_from_slice(&start_nonce.to_le_bytes());
        encoded.extend_from_slice(&count.to_le_bytes());
        encoded.resize(encoded.len() + 65, 0);
        push_batch_transfer_records(&mut encoded, sender_idx, transfers_per_sender);
        let records = &encoded
            [records_start..records_start + transfers_per_sender * BATCH_TRANSFER_RECORD_BYTES];
        let prehash = batch_transfer_prehash(chain_id(), 0, start_nonce, count, records);
        let sig = account.signer.sign_hash_sync(&prehash).expect("batch sign");
        encoded[header_pos + 12..header_pos + 77].copy_from_slice(&sig.as_bytes());
        signed_batches.push((prehash, sig, account.address));
    }
    let build_ms = build_start.elapsed().as_millis() as u64;

    let encoded_bytes = encoded.len();
    let bytes_per_transfer = encoded_bytes as f64 / total_transfers as f64;
    let baseline_bytes = avg_rlp_transfer_bytes * total_transfers as f64;
    let compression = baseline_bytes / encoded_bytes as f64;

    let hash_start = Instant::now();
    let blake3_root = blake3::hash(&encoded);
    let blake3_ms = hash_start.elapsed().as_secs_f64() * 1000.0;
    let hash_start = Instant::now();
    let keccak_root = keccak_hash_bytes(&encoded);
    let keccak_ms = hash_start.elapsed().as_secs_f64() * 1000.0;
    black_box((blake3_root, keccak_root));

    let recover_count = recover_samples.max(1).min(total_transfers);
    let recover_start = Instant::now();
    let mut recovered_checksum = 0u64;
    for i in 0..recover_count {
        let (prehash, sig, expected) = &signed_batches[i % signed_batches.len()];
        let recovered = sig.recover_address_from_prehash(prehash)?;
        if recovered != *expected {
            eyre::bail!("signature recovery mismatch");
        }
        recovered_checksum ^= u64::from_le_bytes(recovered.as_slice()[..8].try_into().unwrap());
    }
    black_box(recovered_checksum);
    let recover_ms = recover_start.elapsed().as_secs_f64() * 1000.0;
    let recover_per_sec = recover_count as f64 / (recover_ms / 1000.0).max(f64::MIN_POSITIVE);
    let per_tx_recover_est_ms = total_transfers as f64 / recover_per_sec * 1000.0;
    let batch_recover_est_ms = senders as f64 / recover_per_sec * 1000.0;

    let mut decode_times = Vec::with_capacity(iters);
    let mut apply_times = Vec::with_capacity(iters);
    let mut verify_times = Vec::with_capacity(iters);
    let mut hash_times = Vec::with_capacity(iters);
    let recipient_count = total_transfers.clamp(1, 2_000_000);

    for _ in 0..iters {
        let mut sender_balances = vec![u128::MAX / 4; senders];
        let mut recipient_balances = vec![0u128; recipient_count];
        let mut sender_nonces = vec![0u64; senders];
        let mut offset = 0usize;

        let decode_start = Instant::now();
        let batch_count =
            u32::from_le_bytes(encoded[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        decode_times.push(decode_start.elapsed().as_secs_f64() * 1000.0);

        let mut apply_ms = 0.0;
        let mut verify_ms = 0.0;
        let mut record_hash_ms = 0.0;
        let mut checksum = 0u128;
        for sender_idx in 0..batch_count {
            let start_nonce = u64::from_le_bytes(encoded[offset..offset + 8].try_into().unwrap());
            let count =
                u32::from_le_bytes(encoded[offset + 8..offset + 12].try_into().unwrap()) as usize;
            let sig = Signature::from_raw(&encoded[offset + 12..offset + 77])?;
            offset += BATCH_TRANSFER_HEADER_BYTES;
            let records_start = offset;
            let records_end = records_start + count * BATCH_TRANSFER_RECORD_BYTES;
            let records = &encoded[records_start..records_end];

            let hash_start = Instant::now();
            let prehash = batch_transfer_prehash(chain_id(), 0, start_nonce, count as u32, records);
            record_hash_ms += hash_start.elapsed().as_secs_f64() * 1000.0;

            let verify_start = Instant::now();
            let recovered = sig.recover_address_from_prehash(&prehash)?;
            if recovered != accounts[sender_idx].address {
                eyre::bail!("decoded signature recovery mismatch");
            }
            verify_ms += verify_start.elapsed().as_secs_f64() * 1000.0;

            let apply_start = Instant::now();
            sender_nonces[sender_idx] = start_nonce;
            for rec in records.as_chunks::<BATCH_TRANSFER_RECORD_BYTES>().0 {
                let recipient_index = u32::from_le_bytes(rec[..4].try_into().unwrap()) as usize;
                let amount = u64::from_le_bytes(rec[4..12].try_into().unwrap()) as u128;
                let recipient = recipient_index % recipient_count;
                sender_balances[sender_idx] = sender_balances[sender_idx].wrapping_sub(amount);
                recipient_balances[recipient] = recipient_balances[recipient].wrapping_add(amount);
                sender_nonces[sender_idx] += 1;
                checksum ^= recipient_balances[recipient];
            }
            apply_ms += apply_start.elapsed().as_secs_f64() * 1000.0;
            offset = records_end;
        }
        black_box((checksum, sender_balances, recipient_balances, sender_nonces));
        apply_times.push(apply_ms);
        verify_times.push(verify_ms);
        hash_times.push(record_hash_ms);
    }

    fn avg(v: &[f64]) -> f64 {
        v.iter().sum::<f64>() / v.len().max(1) as f64
    }
    let decode_ms = avg(&decode_times);
    let apply_ms = avg(&apply_times);
    let verify_ms = avg(&verify_times);
    let record_hash_ms = avg(&hash_times);
    let total_fast_lane_ms = apply_ms + verify_ms + record_hash_ms + decode_ms;
    let fast_lane_tps =
        total_transfers as f64 / (total_fast_lane_ms / 1000.0).max(f64::MIN_POSITIVE);
    let wire_tps_at_1gbps = 125_000_000.0 / bytes_per_transfer;
    let wire_tps_at_10gbps = 1_250_000_000.0 / bytes_per_transfer;

    tracing::info!(
        total_transfers,
        encoded_bytes,
        encoded_mb = format!("{:.2}", encoded_bytes as f64 / 1_000_000.0),
        bytes_per_transfer = format!("{:.3}", bytes_per_transfer),
        avg_rlp_transfer_bytes = format!("{:.1}", avg_rlp_transfer_bytes),
        compression_vs_signed_rlp = format!("{:.1}x", compression),
        build_ms,
        "BATCH_TRANSFER_BENCH: size"
    );
    tracing::info!(
        blake3_ms = format!("{:.3}", blake3_ms),
        keccak_ms = format!("{:.3}", keccak_ms),
        blake3_gbps = format!("{:.2}", encoded_bytes as f64 / (blake3_ms / 1000.0) / 1e9),
        keccak_gbps = format!("{:.2}", encoded_bytes as f64 / (keccak_ms / 1000.0) / 1e9),
        "BATCH_TRANSFER_BENCH: block_hash"
    );
    tracing::info!(
        recover_samples = recover_count,
        recover_ms = format!("{:.3}", recover_ms),
        recover_per_sec = format!("{:.0}", recover_per_sec),
        per_tx_recover_est_ms = format!("{:.1}", per_tx_recover_est_ms),
        batch_recover_est_ms = format!("{:.3}", batch_recover_est_ms),
        ecrecover_reduction = format!("{:.0}x", total_transfers as f64 / senders as f64),
        "BATCH_TRANSFER_BENCH: ecrecover"
    );
    tracing::info!(
        iters,
        decode_ms = format!("{:.3}", decode_ms),
        record_hash_ms = format!("{:.3}", record_hash_ms),
        batch_verify_ms = format!("{:.3}", verify_ms),
        apply_ms = format!("{:.3}", apply_ms),
        total_fast_lane_ms = format!("{:.3}", total_fast_lane_ms),
        fast_lane_tps = format!("{:.0}", fast_lane_tps),
        wire_tps_at_1gbps = format!("{:.0}", wire_tps_at_1gbps),
        wire_tps_at_10gbps = format!("{:.0}", wire_tps_at_10gbps),
        "BATCH_TRANSFER_BENCH: throughput"
    );

    Ok(())
}

/// Partition accounts by RPC index. Returns Vec[rpc_idx] = Vec<account>.
fn partition_by_rpc(accounts: &[Arc<TestAccount>], num_rpcs: usize) -> Vec<Vec<Arc<TestAccount>>> {
    let mut partitions: Vec<Vec<Arc<TestAccount>>> = vec![Vec::new(); num_rpcs];
    for account in accounts {
        partitions[account.rpc_idx].push(account.clone());
    }
    partitions
}

/// Sign a batch. Nonces allocated atomically before signing.
/// Returns (raw_txs, sign_duration, nonce_info).
fn sign_mixed_batch(
    accounts: &[Arc<TestAccount>],
    targets: &[Address],
    batch_size: usize,
    accounts_per_batch: usize,
    erc20_ratio: u8,
) -> (Vec<String>, Duration, Vec<(usize, u64, u64)>) {
    let start = Instant::now();
    let apb = accounts_per_batch.min(accounts.len()).max(1);
    let txs_per_account = batch_size / apb;
    let remainder = batch_size % apb;
    let mut result = Vec::with_capacity(batch_size);
    let mut nonce_info = Vec::with_capacity(apb);
    let mut tx_index: usize = 0;

    for (acct_idx, account) in accounts.iter().take(apb).enumerate() {
        let count = txs_per_account + if acct_idx < remainder { 1 } else { 0 };
        if count == 0 {
            continue;
        }
        let nonce_start = account.nonce.fetch_add(count as u64, Ordering::Relaxed);
        nonce_info.push((acct_idx, nonce_start, count as u64));

        for j in 0..count {
            let nonce = nonce_start + j as u64;
            let is_contract_call = erc20_ratio > 0 && (tx_index % 100) < erc20_ratio as usize;
            tx_index += 1;

            let buf = sign_transaction(account, targets, nonce, is_contract_call);
            result.push(format!("0x{}", hex::encode(&buf)));
        }
    }

    if independent_recipient_order(accounts) {
        let mut records = result.into_iter();
        result = interleave_senders(
            nonce_info
                .iter()
                .map(|(_, _, count)| records.by_ref().take(*count as usize).collect())
                .collect(),
        );
    }
    (result, start.elapsed(), nonce_info)
}

struct BatchResult {
    ok: usize,
    rpc_error: usize,
    http_error: usize,
    latency: Duration,
    needs_resync: bool,
}

async fn send_batch(client: &reqwest::Client, rpc_url: &str, raw_txs: &[String]) -> BatchResult {
    let batch: Vec<serde_json::Value> = raw_txs
        .iter()
        .enumerate()
        .map(|(i, tx)| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_sendRawTransaction",
                "params": [tx],
                "id": i + 1
            })
        })
        .collect();

    let start = Instant::now();
    match client.post(rpc_url).json(&batch).send().await {
        Ok(resp) => match resp.json::<Vec<serde_json::Value>>().await {
            Ok(results) => {
                let latency = start.elapsed();
                let mut ok = 0;
                let mut rpc_error = 0;
                let mut nonce_errors = 0;
                for r in &results {
                    if let Some(err) = r.get("error") {
                        rpc_error += 1;
                        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
                        if msg.contains("nonce")
                            || msg.contains("already known")
                            || msg.contains("replacement")
                            || msg.contains("underpriced")
                        {
                            nonce_errors += 1;
                        }
                    } else {
                        ok += 1;
                    }
                }
                let total = ok + rpc_error;
                let needs_resync = total > 0 && nonce_errors * 2 > total;
                BatchResult {
                    ok,
                    rpc_error,
                    http_error: 0,
                    latency,
                    needs_resync,
                }
            }
            Err(_) => BatchResult {
                ok: 0,
                rpc_error: 0,
                http_error: raw_txs.len(),
                latency: start.elapsed(),
                needs_resync: false,
            },
        },
        Err(_) => BatchResult {
            ok: 0,
            rpc_error: 0,
            http_error: raw_txs.len(),
            latency: start.elapsed(),
            needs_resync: false,
        },
    }
}

async fn rpc_call(
    client: &reqwest::Client,
    rpc_url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": 1
    });
    let resp: serde_json::Value = client
        .post(rpc_url)
        .json(&payload)
        .send()
        .await?
        .json()
        .await?;
    Ok(resp)
}

fn parse_hex_u64(hex: &str) -> u64 {
    u64::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap_or(0)
}

async fn get_nonce(client: &reqwest::Client, rpc_url: &str, address: &Address) -> Result<u64> {
    let resp = rpc_call(
        client,
        rpc_url,
        "eth_getTransactionCount",
        serde_json::json!([format!("{address:?}"), "pending"]),
    )
    .await?;
    parse_nonce_response(&resp)
}

fn parse_nonce_response(resp: &serde_json::Value) -> Result<u64> {
    eyre::ensure!(
        resp.get("error").is_none(),
        "nonce RPC returned an error: {}",
        resp["error"]
    );
    let raw = resp["result"]
        .as_str()
        .and_then(|v| v.strip_prefix("0x"))
        .ok_or_else(|| eyre::eyre!("missing or invalid nonce RPC result"))?;
    Ok(u64::from_str_radix(raw, 16)?)
}

async fn get_block_number(client: &reqwest::Client, rpc_url: &str) -> Result<u64> {
    let resp = rpc_call(client, rpc_url, "eth_blockNumber", serde_json::json!([])).await?;
    Ok(parse_hex_u64(resp["result"].as_str().unwrap_or("0x0")))
}

async fn get_txpool_status(client: &reqwest::Client, rpc_url: &str) -> Result<(u64, u64)> {
    let resp = rpc_call(client, rpc_url, "txpool_status", serde_json::json!([])).await?;
    let pending = parse_hex_u64(resp["result"]["pending"].as_str().unwrap_or("0x0"));
    let queued = parse_hex_u64(resp["result"]["queued"].as_str().unwrap_or("0x0"));
    Ok((pending, queued))
}

#[derive(Debug)]
struct BlockInfo {
    number: u64,
    timestamp: u64,
    tx_count: u64,
    gas_used: u64,
    gas_limit: u64,
}

async fn get_block_info(client: &reqwest::Client, rpc_url: &str, block: u64) -> Result<BlockInfo> {
    let resp = rpc_call(
        client,
        rpc_url,
        "eth_getBlockByNumber",
        serde_json::json!([format!("0x{:x}", block), false]),
    )
    .await?;
    let b = &resp["result"];
    let tx_count = b["transactions"]
        .as_array()
        .map(|a| a.len() as u64)
        .unwrap_or(0);
    Ok(BlockInfo {
        number: block,
        timestamp: parse_hex_u64(b["timestamp"].as_str().unwrap_or("0x0")),
        tx_count,
        gas_used: parse_hex_u64(b["gasUsed"].as_str().unwrap_or("0x0")),
        gas_limit: parse_hex_u64(b["gasLimit"].as_str().unwrap_or("0x0")),
    })
}

/// Parallel nonce sync using concurrent requests
async fn sync_nonces_parallel(
    accounts: &[Arc<TestAccount>],
    rpc_urls: &[String],
    client: &reqwest::Client,
) -> Result<()> {
    let start = Instant::now();
    let mut handles = Vec::new();

    for account in accounts.iter() {
        let client = client.clone();
        let rpc_url = rpc_urls[account.rpc_idx].clone();
        let account = account.clone();
        handles.push(tokio::spawn(async move {
            let nonce = get_nonce(&client, &rpc_url, &account.address).await?;
            Ok::<_, eyre::Report>((account, nonce))
        }));
    }

    let mut synced = Vec::with_capacity(accounts.len());
    for handle in handles {
        synced.push(handle.await??);
    }
    for (account, nonce) in synced {
        account.nonce.store(nonce, Ordering::Relaxed);
    }

    tracing::info!(
        accounts = accounts.len(),
        elapsed_ms = start.elapsed().as_millis(),
        "Nonces synced (parallel)"
    );
    Ok(())
}

/// Resync nonces for a subset of accounts
async fn resync_account_nonces(
    accounts: &[Arc<TestAccount>],
    rpc_url: &str,
    client: &reqwest::Client,
) {
    let mut handles = Vec::new();
    for account in accounts.iter() {
        let client = client.clone();
        let rpc_url = rpc_url.to_string();
        let account = account.clone();
        handles.push(tokio::spawn(async move {
            if let Ok(nonce) = get_nonce(&client, &rpc_url, &account.address).await {
                account.nonce.store(nonce, Ordering::Relaxed);
            }
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }
}

/// Backpressure monitor: polls txpool and sets shared flag.
/// Runs as a background task, does NOT block senders.
fn spawn_backpressure_monitor(
    client: reqwest::Client,
    rpc_url: String,
    bp_active: Arc<AtomicBool>,
    max_pool: u64,
    resume_pool: u64,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut was_active = false;
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;

            if let Ok((pending, _)) = get_txpool_status(&client, &rpc_url).await {
                if !was_active && pending > max_pool {
                    bp_active.store(true, Ordering::Relaxed);
                    was_active = true;
                    stats.backpressure_pauses.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(pending, max_pool, "backpressure: ACTIVE");
                } else if was_active && pending < resume_pool {
                    bp_active.store(false, Ordering::Relaxed);
                    was_active = false;
                    tracing::debug!(pending, resume_pool, "backpressure: released");
                }
            }
        }
    })
}

/// Signed batch ready to send.
struct SignedBatch {
    raw_txs: Vec<String>,
    group_start: usize,
    group_end: usize,
}

#[derive(Clone, Copy)]
struct IngestPacerConfig {
    soft_resume: u64,
    soft_target: u64,
    hard_target: u64,
    hard_cap: u64,
    target_spread: u64,
    pool_poll_ms: u64,
}

#[derive(Clone, Copy)]
struct IngestPacer {
    soft_resume: u64,
    soft_target: u64,
    hard_target: u64,
    batch_size: u64,
    jitter_ms: u64,
}

impl IngestPacerConfig {
    fn for_endpoint(
        self,
        endpoint_idx: usize,
        endpoint_count: usize,
        batch_size: usize,
    ) -> IngestPacer {
        let spread_slot = if endpoint_count <= 1 || self.target_spread == 0 {
            0
        } else {
            self.target_spread.saturating_mul(endpoint_idx as u64)
                / (endpoint_count as u64).saturating_sub(1).max(1)
        };
        let soft_resume = self.soft_resume.saturating_add(spread_slot / 2);
        let soft_target = self.soft_target.saturating_add(spread_slot);
        let hard_target = self
            .hard_target
            .max(soft_target.saturating_add(batch_size as u64 * 4))
            .saturating_add(spread_slot / 2)
            .min(
                self.hard_cap
                    .max(soft_target.saturating_add(batch_size as u64 * 4)),
            );

        IngestPacer {
            soft_resume,
            soft_target,
            hard_target,
            batch_size: batch_size.max(1) as u64,
            jitter_ms: 7 + ((endpoint_idx as u64 * 11) % 17),
        }
    }
}

impl IngestPacer {
    fn delay_for(self, pool_pending: u64, gate_active: bool) -> Duration {
        let delay_ms = if gate_active || pool_pending >= self.hard_target {
            let over = pool_pending.saturating_sub(self.soft_resume);
            140 + (over / self.batch_size.max(1)).saturating_mul(3)
        } else if pool_pending >= self.soft_target {
            let span = self.hard_target.saturating_sub(self.soft_target).max(1);
            let over = pool_pending.saturating_sub(self.soft_target);
            35 + over.saturating_mul(95) / span
        } else if pool_pending >= self.soft_resume {
            let span = self.soft_target.saturating_sub(self.soft_resume).max(1);
            let over = pool_pending.saturating_sub(self.soft_resume);
            8 + over.saturating_mul(32) / span
        } else {
            0
        };

        if delay_ms == 0 {
            Duration::ZERO
        } else {
            let cap_ms = if gate_active { 900 } else { 220 };
            Duration::from_millis((delay_ms + self.jitter_ms).min(cap_ms))
        }
    }
}

struct IngestAck {
    accepted: u64,
    pool_pending: u64,
    consumed: u64,
    credit_available: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IngestAckMode {
    Unknown,
    Legacy,
    Extended,
    CreditProbe,
}

impl IngestAckMode {
    fn has_consumed_field(self) -> bool {
        !matches!(self, Self::Legacy)
    }

    fn supports_credit_probe(self) -> bool {
        matches!(self, Self::CreditProbe)
    }
}

fn ingest_credit_probe_requested() -> bool {
    matches!(
        std::env::var("N42_INGEST_CREDIT_PROBE").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")
    )
}

fn ingest_extended_ack_requested() -> bool {
    matches!(
        std::env::var("N42_INGEST_EXTENDED_ACK").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")
    )
}

fn decode_ingest_ack(base: [u8; 8], extra: Option<[u8; 4]>, credit: Option<[u8; 4]>) -> IngestAck {
    IngestAck {
        accepted: u32::from_le_bytes(base[0..4].try_into().unwrap()) as u64,
        pool_pending: u32::from_le_bytes(base[4..8].try_into().unwrap()) as u64,
        consumed: extra
            .map(|buf| u32::from_le_bytes(buf) as u64)
            .unwrap_or_default(),
        credit_available: credit
            .map(|buf| u32::from_le_bytes(buf) as u64)
            .unwrap_or_default(),
    }
}

async fn try_read_ack_suffix<const N: usize>(
    stream: &mut TcpStream,
    timeout_ms: u64,
) -> std::io::Result<Option<[u8; N]>> {
    let mut buf = [0u8; N];
    match tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        stream.read_exact(&mut buf),
    )
    .await
    {
        Ok(Ok(_)) => Ok(Some(buf)),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(None),
    }
}

async fn detect_ingest_ack_mode(
    stream: &mut TcpStream,
    requested_probe: bool,
    requested_extended: bool,
    base: [u8; 8],
) -> std::io::Result<(IngestAckMode, IngestAck)> {
    let detect_timeout_ms = if requested_probe || requested_extended {
        50
    } else {
        15
    };
    let Some(consumed) = try_read_ack_suffix::<4>(stream, detect_timeout_ms).await? else {
        return Ok((IngestAckMode::Legacy, decode_ingest_ack(base, None, None)));
    };
    let credit = try_read_ack_suffix::<4>(stream, detect_timeout_ms).await?;
    let mode = if credit.is_some() {
        IngestAckMode::CreditProbe
    } else {
        IngestAckMode::Extended
    };
    Ok((mode, decode_ingest_ack(base, Some(consumed), credit)))
}

async fn read_ingest_ack(
    stream: &mut TcpStream,
    ack_mode: &mut IngestAckMode,
    requested_probe: bool,
    requested_extended: bool,
) -> std::io::Result<IngestAck> {
    match ack_mode {
        IngestAckMode::Legacy => {
            let mut base = [0u8; 8];
            stream.read_exact(&mut base).await?;
            Ok(decode_ingest_ack(base, None, None))
        }
        IngestAckMode::Extended => {
            let mut base = [0u8; 8];
            let mut consumed = [0u8; 4];
            stream.read_exact(&mut base).await?;
            stream.read_exact(&mut consumed).await?;
            Ok(decode_ingest_ack(base, Some(consumed), None))
        }
        IngestAckMode::CreditProbe => {
            let mut base = [0u8; 8];
            let mut consumed = [0u8; 4];
            let mut credit = [0u8; 4];
            stream.read_exact(&mut base).await?;
            stream.read_exact(&mut consumed).await?;
            stream.read_exact(&mut credit).await?;
            Ok(decode_ingest_ack(base, Some(consumed), Some(credit)))
        }
        IngestAckMode::Unknown => {
            let mut base = [0u8; 8];
            stream.read_exact(&mut base).await?;
            let (mode, ack) =
                detect_ingest_ack_mode(stream, requested_probe, requested_extended, base).await?;
            *ack_mode = mode;
            tracing::info!(?mode, "detected ingest ACK mode");
            Ok(ack)
        }
    }
}

async fn wait_for_ingest_credit(
    stream: &mut TcpStream,
    ack_mode: &mut IngestAckMode,
    requested_extended: bool,
) -> std::io::Result<IngestAck> {
    debug_assert!(ack_mode.supports_credit_probe());
    stream.write_all(&u32::MAX.to_le_bytes()).await?;
    read_ingest_ack(stream, ack_mode, true, requested_extended).await
}

fn ack_consumed(ack_mode: IngestAckMode, ack: &IngestAck, chunk_len: u64) -> u64 {
    if ack_mode.has_consumed_field() {
        ack.consumed.min(chunk_len)
    } else if ack.accepted == 0 {
        0
    } else {
        chunk_len
    }
}

async fn wait_for_pool_window(
    client: &reqwest::Client,
    rpc_url: &str,
    stop: &Arc<AtomicBool>,
    endpoint: &str,
    pending_before: u64,
    resume_pending: u64,
    poll_ms: u64,
) -> (u64, u64) {
    if poll_ms == 0 || pending_before < resume_pending {
        return (0, pending_before);
    }

    let poll_interval = Duration::from_millis(poll_ms.max(25));
    let wait_start = Instant::now();
    let mut observed_pending = pending_before;

    while !stop.load(Ordering::Relaxed) && observed_pending >= resume_pending {
        tokio::time::sleep(poll_interval).await;
        match get_txpool_status(client, rpc_url).await {
            Ok((pending, _)) => observed_pending = pending,
            Err(_) => break,
        }
    }

    let wait_ms = wait_start.elapsed().as_millis() as u64;
    if wait_ms >= 500 {
        tracing::info!(
            endpoint,
            pending_before,
            pending_after = observed_pending,
            wait_ms,
            "pool pacer: waited for pool window"
        );
    }

    (wait_ms, observed_pending)
}

/// Per-RPC pipelined sender: signer and sender run concurrently via channel.
///
/// v9 architecture:
///   Signer task → [bounded channel (depth=4)] → Sender task → [fire-and-forget HTTP]
///
/// This overlaps signing batch N+1 with sending batch N, roughly doubling throughput.
#[allow(clippy::too_many_arguments)]
async fn sender_loop(
    rpc_idx: usize,
    accounts: Vec<Arc<TestAccount>>,
    targets: Vec<Address>,
    rpc_url: String,
    client: reqwest::Client,
    stats: Arc<Stats>,
    semaphore: Arc<Semaphore>,
    target_tps: u64,
    batch_size: usize,
    accounts_per_batch: usize,
    erc20_ratio: u8,
    duration: Duration,
    bp_active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    if accounts.is_empty() {
        return;
    }

    let num_accounts = accounts.len();
    let apb = accounts_per_batch.min(num_accounts).max(1);

    // Cap batch size: at most 20 txs per account, and respect per-RPC TPS target
    let actual_batch_size = if target_tps > 0 {
        batch_size
            .min(apb * 20) // max 20 txs/account/batch
            .min((target_tps as usize * 2).max(50)) // don't overshoot 2x per-RPC TPS
    } else {
        batch_size.min(apb * 20)
    };

    let num_groups = num_accounts.div_ceil(apb);

    // Pipeline depth: how many pre-signed batches to buffer
    let pipeline_depth = 4usize;

    // Rate limiter: if target_tps > 0, compute min interval between batch sends
    let batch_interval = if target_tps > 0 {
        let batches_per_sec = (target_tps as f64 / actual_batch_size as f64).ceil() as u64;
        Some(Duration::from_secs_f64(1.0 / batches_per_sec.max(1) as f64))
    } else {
        None
    };

    tracing::debug!(
        rpc_idx,
        num_accounts,
        apb,
        actual_batch_size,
        pipeline_depth,
        batch_interval_ms = batch_interval.map(|d| d.as_millis() as u64).unwrap_or(0),
        "sender_loop v9 (pipelined) started"
    );

    // Channel between signer and sender
    let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<SignedBatch>(pipeline_depth);

    // === Signer task: continuously signs batches and pushes to channel ===
    let signer_accounts = accounts.clone();
    let signer_targets = targets;
    let signer_stop = stop.clone();
    let signer_bp = bp_active.clone();
    let signer_stats = stats.clone();
    let signer_handle = tokio::spawn(async move {
        let start = Instant::now();
        let mut group_idx: usize = 0;

        while start.elapsed() < duration && !signer_stop.load(Ordering::Relaxed) {
            // Respect backpressure
            if signer_bp.load(Ordering::Relaxed) {
                let pause_start = Instant::now();
                tokio::time::sleep(Duration::from_millis(50)).await;
                signer_stats
                    .backpressure_ms
                    .fetch_add(pause_start.elapsed().as_millis() as u64, Ordering::Relaxed);
                continue;
            }

            let group_start = (group_idx % num_groups) * apb;
            let group_end = (group_start + apb).min(num_accounts);
            let group: Vec<Arc<TestAccount>> = signer_accounts[group_start..group_end].to_vec();

            let targets_clone = signer_targets.clone();
            let bs = actual_batch_size;
            let gl = group.len();
            let er = erc20_ratio;
            let sign_result = tokio::task::spawn_blocking(move || {
                sign_mixed_batch(&group, &targets_clone, bs, gl, er)
            })
            .await;

            let (raw_txs, sign_time, _nonce_info) = match sign_result {
                Ok(r) => r,
                Err(_) => continue,
            };

            signer_stats
                .sign_time_ns
                .fetch_add(sign_time.as_nanos() as u64, Ordering::Relaxed);
            signer_stats
                .sign_count
                .fetch_add(raw_txs.len() as u64, Ordering::Relaxed);

            let batch = SignedBatch {
                raw_txs,
                group_start,
                group_end,
            };
            if batch_tx.send(batch).await.is_err() {
                break; // receiver dropped
            }

            group_idx += 1;
        }
    });

    // === Sender task: drains channel and fires off HTTP requests ===
    let mut last_send = Instant::now();
    while let Some(batch) = batch_rx.recv().await {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // Rate limiting: ensure minimum interval between sends
        if let Some(interval) = batch_interval {
            let since_last = last_send.elapsed();
            if since_last < interval {
                tokio::time::sleep(interval - since_last).await;
            }
        }
        last_send = Instant::now();

        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let client_clone = client.clone();
        let stats_clone = stats.clone();
        let rpc_url_clone = rpc_url.clone();
        let resync_accounts: Vec<Arc<TestAccount>> =
            accounts[batch.group_start..batch.group_end].to_vec();

        tokio::spawn(async move {
            let result = send_batch(&client_clone, &rpc_url_clone, &batch.raw_txs).await;
            stats_clone
                .sent
                .fetch_add(result.ok as u64, Ordering::Relaxed);
            stats_clone
                .rpc_errors
                .fetch_add(result.rpc_error as u64, Ordering::Relaxed);
            stats_clone
                .http_errors
                .fetch_add(result.http_error as u64, Ordering::Relaxed);
            stats_clone
                .rpc_latency_ns
                .fetch_add(result.latency.as_nanos() as u64, Ordering::Relaxed);
            stats_clone
                .rpc_latency_count
                .fetch_add(1, Ordering::Relaxed);

            if result.needs_resync {
                stats_clone.nonce_resyncs.fetch_add(1, Ordering::Relaxed);
                resync_account_nonces(&resync_accounts, &rpc_url_clone, &client_clone).await;
            }

            drop(permit);
        });
    }

    signer_handle.abort();
}

/// Pre-sign all transactions into memory, grouped by RPC endpoint.
/// Returns Vec[rpc_idx] = Vec<raw_tx_hex>.
fn presign_all(
    accounts: &[Arc<TestAccount>],
    targets: &[Address],
    total: u64,
    num_rpcs: usize,
    erc20_ratio: u8,
) -> Vec<Vec<String>> {
    let num_accounts = accounts.len();
    let txs_per_account = (total as usize) / num_accounts;
    let remainder = (total as usize) % num_accounts;

    tracing::info!(
        total,
        num_accounts,
        txs_per_account,
        remainder,
        num_rpcs,
        erc20_ratio,
        "Pre-signing transactions..."
    );

    let start = Instant::now();

    let per_account_results: Vec<(usize, Vec<String>)> = signing_pool().install(|| {
        accounts
            .par_iter()
            .enumerate()
            .map(|(acct_idx, account)| {
                let count = txs_per_account + usize::from(acct_idx < remainder);
                let nonce_start = reserve_nonces(account, count).expect("valid nonce range");
                let txs = (0..count)
                    .map(|j| {
                        let contract = erc20_ratio > 0
                            && (acct_idx * txs_per_account + j) % 100 < erc20_ratio as usize;
                        format!(
                            "0x{}",
                            hex::encode(sign_transaction(
                                account,
                                targets,
                                nonce_start + j as u64,
                                contract
                            ))
                        )
                    })
                    .collect();
                (account.rpc_idx, txs)
            })
            .collect()
    });

    let mut by_rpc: Vec<Vec<Vec<String>>> = vec![Vec::new(); num_rpcs];
    for (rpc_idx, txs) in per_account_results {
        by_rpc[rpc_idx].push(txs);
    }
    let grouped: Vec<Vec<String>> = by_rpc
        .into_iter()
        .map(|groups| {
            if independent_recipient_order(accounts) {
                interleave_senders(groups)
            } else {
                groups.into_iter().flatten().collect()
            }
        })
        .collect();
    let total_signed: usize = grouped.iter().map(Vec::len).sum();

    let elapsed = start.elapsed();
    let sign_rate = total_signed as f64 / elapsed.as_secs_f64();
    tracing::info!(
        total_signed,
        elapsed_ms = elapsed.as_millis(),
        sign_rate = format!("{:.0}/s", sign_rate),
        per_rpc = grouped
            .iter()
            .map(|g| g.len())
            .collect::<Vec<_>>()
            .as_slice()
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(","),
        "Pre-sign complete"
    );

    grouped
}

/// Binary file format for pre-signed transactions:
/// Header: b"N42T" (4) + version (1) + chain_id (8) + num_rpcs (4) + total_txs (8) = 25 bytes
/// Per-RPC: tx_count (8 bytes), then for each tx: tx_len (2 bytes) + tx_bytes
const FILE_MAGIC: &[u8; 4] = b"N42T";
const FILE_VERSION: u8 = 2;

/// Raw EIP-2718 encoded transaction bytes paired with 20-byte sender address.
type RawTxWithSender = (Vec<u8>, [u8; 20]);

/// Pre-sign transactions and save to binary file (raw RLP, not hex).
fn presign_and_save(
    accounts: &[Arc<TestAccount>],
    targets: &[Address],
    total: u64,
    num_rpcs: usize,
    erc20_ratio: u8,
    path: &str,
) -> Result<()> {
    eyre::ensure!(
        !accounts.is_empty() && !targets.is_empty(),
        "empty signing accounts or recipients"
    );
    eyre::ensure!(
        num_rpcs > 0
            && num_rpcs <= u32::MAX as usize
            && accounts.iter().all(|a| a.rpc_idx < num_rpcs),
        "invalid signing RPC groups"
    );
    let total = usize::try_from(total)?;
    let per_account = total / accounts.len();
    let remainder = total % accounts.len();
    let start = Instant::now();
    let path = Path::new(path);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staging = tempfile::NamedTempFile::new_in(parent)?;
    let pool = signing_pool();
    let counts: Vec<_> = (0..accounts.len())
        .map(|i| per_account + usize::from(i < remainder))
        .collect();
    let nonces: Vec<_> = accounts
        .iter()
        .zip(&counts)
        .map(|(a, count)| reserve_nonces(a, *count))
        .collect::<Result<_>>()?;
    let mut total_bytes = 25u64;
    {
        let mut w = BufWriter::with_capacity(8 * 1024 * 1024, staging.as_file_mut());
        w.write_all(FILE_MAGIC)?;
        w.write_all(&[FILE_VERSION])?;
        w.write_all(&chain_id().to_le_bytes())?;
        w.write_all(&(num_rpcs as u32).to_le_bytes())?;
        w.write_all(&(total as u64).to_le_bytes())?;
        for rpc_idx in 0..num_rpcs {
            let count: usize = accounts
                .iter()
                .enumerate()
                .filter(|(_, a)| a.rpc_idx == rpc_idx)
                .map(|(i, _)| counts[i])
                .sum();
            w.write_all(&(count as u64).to_le_bytes())?;
            total_bytes += 8;
            let indices: Vec<_> = accounts
                .iter()
                .enumerate()
                .filter(|(_, a)| a.rpc_idx == rpc_idx)
                .map(|(i, _)| i)
                .collect();
            let max_count = indices.iter().map(|&i| counts[i]).max().unwrap_or(0);
            let mut jobs: Box<dyn Iterator<Item = (usize, usize)> + '_> =
                if independent_recipient_order(accounts) {
                    Box::new((0..max_count).flat_map(|j| {
                        indices.iter().copied().filter_map({
                            let counts = &counts;
                            move |i| (j < counts[i]).then_some((i, j))
                        })
                    }))
                } else {
                    Box::new(
                        indices
                            .iter()
                            .copied()
                            .flat_map(|i| (0..counts[i]).map(move |j| (i, j))),
                    )
                };
            // Bound memory by 1024 records per worker while retaining the chosen
            // global order across chunk boundaries and parallel completion order.
            loop {
                let batch: Vec<_> = jobs
                    .by_ref()
                    .take(1024 * pool.current_num_threads())
                    .collect();
                if batch.is_empty() {
                    break;
                }
                let signed: Vec<Vec<_>> = pool.install(|| {
                    batch
                        .par_chunks(1024)
                        .map(|chunk| {
                            chunk
                                .iter()
                                .map(|&(i, j)| {
                                    let contract = erc20_ratio > 0
                                        && (i * per_account + j) % 100 < erc20_ratio as usize;
                                    (
                                        sign_transaction(
                                            &accounts[i],
                                            targets,
                                            nonces[i] + j as u64,
                                            contract,
                                        ),
                                        accounts[i].address,
                                    )
                                })
                                .collect()
                        })
                        .collect()
                });
                for chunk in signed {
                    for (tx, sender) in chunk {
                        w.write_all(&u16::try_from(tx.len())?.to_le_bytes())?;
                        w.write_all(&tx)?;
                        w.write_all(sender.as_slice())?;
                        total_bytes += 2 + tx.len() as u64 + 20;
                    }
                }
            }
        }
        w.flush()?;
    }
    staging.as_file().sync_all()?;
    staging.persist(path)?;
    std::fs::File::open(parent)?.sync_all()?;
    tracing::info!(path = %path.display(), total, total_bytes, signing_threads = pool.current_num_threads(), elapsed_ms = start.elapsed().as_millis(), "Pre-signed file atomically published");
    Ok(())
}

fn validate_file_counts(file_size: u64, groups: usize, total: u64, version: u8) -> Result<()> {
    let minimum_record = if version == 2 { 23 } else { 3 };
    let minimum_size = 25u128 + groups as u128 * 8 + u128::from(total) * minimum_record;
    eyre::ensure!(
        groups > 0 && minimum_size <= u128::from(file_size),
        "invalid or truncated presign file counts"
    );
    Ok(())
}

fn validate_file_end(r: &mut impl IoRead, loaded: u64, total: u64) -> Result<()> {
    eyre::ensure!(
        loaded == total,
        "presign transaction count mismatch: {loaded} != {total}"
    );
    let mut tail = [0u8; 1];
    eyre::ensure!(r.read(&mut tail)? == 0, "trailing bytes in presign file");
    Ok(())
}

/// Load pre-signed transactions from binary file → Vec[rpc_idx] = Vec<hex_string>.
fn load_presigned(path: &str) -> Result<Vec<Vec<String>>> {
    let start = Instant::now();
    let file = std::fs::File::open(path)?;
    let file_size = file.metadata()?.len();
    let mut r = BufReader::with_capacity(8 * 1024 * 1024, file);

    // Read header
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != FILE_MAGIC {
        eyre::bail!("Invalid file magic: expected N42T, got {:?}", magic);
    }

    let mut version = [0u8; 1];
    r.read_exact(&mut version)?;
    let file_version = version[0];
    if file_version != 1 && file_version != 2 {
        eyre::bail!("Unsupported file version: {}", file_version);
    }

    let mut chain_id_buf = [0u8; 8];
    r.read_exact(&mut chain_id_buf)?;
    let chain_id = u64::from_le_bytes(chain_id_buf);
    if chain_id != crate::chain_id() {
        eyre::bail!(
            "Chain ID mismatch: file={}, expected={}",
            chain_id,
            crate::chain_id()
        );
    }

    let mut num_rpcs_buf = [0u8; 4];
    r.read_exact(&mut num_rpcs_buf)?;
    let num_rpcs = u32::from_le_bytes(num_rpcs_buf) as usize;

    let mut total_txs_buf = [0u8; 8];
    r.read_exact(&mut total_txs_buf)?;
    let total_txs = u64::from_le_bytes(total_txs_buf);

    tracing::info!(
        path,
        file_size_mb = file_size / (1024 * 1024),
        num_rpcs,
        total_txs,
        file_version,
        "Loading pre-signed transactions..."
    );

    validate_file_counts(file_size, num_rpcs, total_txs, file_version)?;

    // Read per-RPC tx data (v2 has 20-byte sender after each tx, skip it for hex mode)
    let mut grouped: Vec<Vec<String>> = Vec::with_capacity(num_rpcs);
    let mut loaded = 0u64;
    let mut tx_buf = vec![0u8; 65536]; // reusable buffer

    for rpc_idx in 0..num_rpcs {
        let mut count_buf = [0u8; 8];
        r.read_exact(&mut count_buf)?;
        let tx_count = usize::try_from(u64::from_le_bytes(count_buf))?;
        eyre::ensure!(
            tx_count as u64 <= total_txs - loaded,
            "RPC group exceeds declared total"
        );

        let mut txs = Vec::with_capacity(tx_count);
        for _ in 0..tx_count {
            let mut len_buf = [0u8; 2];
            r.read_exact(&mut len_buf)?;
            let tx_len = u16::from_le_bytes(len_buf) as usize;
            eyre::ensure!(tx_len > 0, "empty signed transaction");
            r.read_exact(&mut tx_buf[..tx_len])?;
            if file_version >= 2 {
                // Skip 20-byte sender in v2 format (not needed for RPC hex mode)
                let mut sender_skip = [0u8; 20];
                r.read_exact(&mut sender_skip)?;
            }
            txs.push(format!("0x{}", hex::encode(&tx_buf[..tx_len])));
            loaded += 1;
        }

        if rpc_idx == 0 || rpc_idx == num_rpcs - 1 {
            tracing::info!(rpc_idx, txs = txs.len(), "RPC group loaded");
        }
        grouped.push(txs);
    }

    validate_file_end(&mut r, loaded, total_txs)?;
    let elapsed = start.elapsed();
    let load_rate = loaded as f64 / elapsed.as_secs_f64();
    tracing::info!(
        total_loaded = loaded,
        elapsed_ms = elapsed.as_millis(),
        load_rate = format!("{:.0}/s", load_rate),
        mem_estimate_mb = loaded * 240 / (1024 * 1024),
        "Pre-signed transactions loaded"
    );

    Ok(grouped)
}

/// Load pre-signed transactions as raw binary bytes with sender addresses (v2 format).
/// Returns Vec[rpc_idx] = Vec<(tx_bytes, sender_20bytes)>.
fn load_presigned_binary(path: &str, num_endpoints: usize) -> Result<Vec<Vec<RawTxWithSender>>> {
    eyre::ensure!(
        num_endpoints > 0,
        "at least one ingest endpoint is required"
    );
    let start = Instant::now();
    let file = std::fs::File::open(path)?;
    let file_size = file.metadata()?.len();
    let mut r = BufReader::with_capacity(8 * 1024 * 1024, file);

    // Read header
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != FILE_MAGIC {
        eyre::bail!("Invalid file magic");
    }

    let mut version = [0u8; 1];
    r.read_exact(&mut version)?;
    if version[0] != FILE_VERSION {
        eyre::bail!(
            "Unsupported file version: {} (expected {})",
            version[0],
            FILE_VERSION
        );
    }

    let mut chain_id_buf = [0u8; 8];
    r.read_exact(&mut chain_id_buf)?;
    let chain_id = u64::from_le_bytes(chain_id_buf);
    if chain_id != crate::chain_id() {
        eyre::bail!(
            "Chain ID mismatch: file={}, expected={}",
            chain_id,
            crate::chain_id()
        );
    }

    let mut num_rpcs_buf = [0u8; 4];
    r.read_exact(&mut num_rpcs_buf)?;
    let file_num_rpcs = u32::from_le_bytes(num_rpcs_buf) as usize;

    let mut total_txs_buf = [0u8; 8];
    r.read_exact(&mut total_txs_buf)?;
    let total_txs = u64::from_le_bytes(total_txs_buf);

    tracing::info!(
        path,
        file_size_mb = file_size / (1024 * 1024),
        file_num_rpcs,
        total_txs,
        num_endpoints,
        "Loading pre-signed transactions (binary v2 with sender)..."
    );

    validate_file_counts(file_size, file_num_rpcs, total_txs, version[0])?;
    let mut loaded = 0u64;

    // Read per-RPC tx data with sender, preserving nonce ordering per account.
    let mut file_groups: Vec<Vec<RawTxWithSender>> = Vec::with_capacity(file_num_rpcs);
    let mut tx_buf = vec![0u8; 65536];

    for _ in 0..file_num_rpcs {
        let mut count_buf = [0u8; 8];
        r.read_exact(&mut count_buf)?;
        let tx_count = usize::try_from(u64::from_le_bytes(count_buf))?;
        eyre::ensure!(
            tx_count as u64 <= total_txs - loaded,
            "RPC group exceeds declared total"
        );
        loaded += tx_count as u64;

        let mut txs = Vec::with_capacity(tx_count);
        for _ in 0..tx_count {
            let mut len_buf = [0u8; 2];
            r.read_exact(&mut len_buf)?;
            let tx_len = u16::from_le_bytes(len_buf) as usize;
            eyre::ensure!(tx_len > 0, "empty signed transaction");
            r.read_exact(&mut tx_buf[..tx_len])?;
            let mut sender = [0u8; 20];
            r.read_exact(&mut sender)?;
            txs.push((tx_buf[..tx_len].to_vec(), sender));
        }
        file_groups.push(txs);
    }

    validate_file_end(&mut r, loaded, total_txs)?;

    // Map file RPC groups to ingest endpoints.
    // When file has fewer groups than endpoints, redistribute by sender address
    // to ensure each account's txs stay on the same endpoint (preserving nonce order).
    let mut grouped: Vec<Vec<RawTxWithSender>> = vec![Vec::new(); num_endpoints];
    if file_groups.len() >= num_endpoints {
        // File has enough groups: map groups directly to endpoints
        for (i, txs) in file_groups.into_iter().enumerate() {
            grouped[i % num_endpoints].extend(txs);
        }
    } else {
        // File has fewer groups (e.g., 1 RPC): redistribute by sender
        // Group txs by sender, then assign each sender's batch to an endpoint
        let all_txs: Vec<RawTxWithSender> = file_groups.into_iter().flatten().collect();
        let mut sender_groups: std::collections::BTreeMap<[u8; 20], Vec<RawTxWithSender>> =
            std::collections::BTreeMap::new();
        for tx in all_txs {
            sender_groups.entry(tx.1).or_default().push(tx);
        }
        // Distribute senders round-robin across endpoints
        for (i, (_sender, txs)) in sender_groups.into_iter().enumerate() {
            grouped[i % num_endpoints].extend(txs);
        }
        tracing::info!(
            "Redistributed single-group presign across {} endpoints by sender",
            num_endpoints
        );
    }

    let elapsed = start.elapsed();
    let loaded = grouped.iter().map(|g| g.len()).sum::<usize>();
    tracing::info!(
        total_loaded = loaded,
        elapsed_ms = elapsed.as_millis(),
        per_endpoint = grouped
            .iter()
            .map(|g| g.len().to_string())
            .collect::<Vec<_>>()
            .join(","),
        "Binary v2 load complete (with sender)"
    );

    Ok(grouped)
}

/// Binary TCP ingest mode: stream raw txs with sender over TCP to node ingest servers.
fn write_bench_marker(name: &str) {
    let Ok(dir) = std::env::var("N42_BENCH_MARKER_DIR") else {
        return;
    };
    let timestamp_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    if let Err(error) = std::fs::create_dir_all(&dir).and_then(|()| {
        std::fs::write(
            std::path::Path::new(&dir).join(name),
            timestamp_ns.to_string(),
        )
    }) {
        tracing::warn!(%error, name, "could not write benchmark marker");
    }
}

async fn wait_for_bench_start_gate() {
    let Ok(gate) = std::env::var("N42_BENCH_START_GATE_FILE") else {
        return;
    };
    write_bench_marker("ingest-ready.ns");
    tracing::info!(%gate, "waiting for external benchmark start gate");
    while !std::path::Path::new(&gate).exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ingest_mode(
    endpoints: &[String],
    presigned: Vec<Vec<RawTxWithSender>>,
    batch_size: usize,
    target_tps: u64,
    pacer_cfg: IngestPacerConfig,
    stats: &Arc<Stats>,
    rpc_urls: &[String],
    client: &reqwest::Client,
    start_block: u64,
    duration_secs: u64,
) {
    wait_for_bench_start_gate().await;
    let start = Instant::now();
    write_bench_marker("ingest-start.ns");
    let stop = Arc::new(AtomicBool::new(false));

    // Monitor using RPC (ingest via TCP, monitoring via JSON-RPC)
    let monitor_client = client.clone();
    let monitor_rpc = rpc_urls[0].clone();
    let monitor_stats = stats.clone();
    let monitor_stop = stop.clone();
    let monitor_handle = tokio::spawn(async move {
        let mut last_block = start_block;
        let mut last_time = Instant::now();
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.tick().await;
        loop {
            interval.tick().await;
            if monitor_stop.load(Ordering::Relaxed) {
                break;
            }
            let now_block = get_block_number(&monitor_client, &monitor_rpc)
                .await
                .unwrap_or(last_block);
            if now_block > last_block {
                let mut recent_txs = 0u64;
                let check_from = if now_block > last_block + 5 {
                    now_block - 5
                } else {
                    last_block
                };
                for b in (check_from + 1)..=now_block {
                    if let Ok(info) = get_block_info(&monitor_client, &monitor_rpc, b).await {
                        recent_txs += info.tx_count;
                    }
                }
                let dt = last_time.elapsed().as_secs_f64();
                let sent = monitor_stats.sent.load(Ordering::Relaxed);
                let pool = get_txpool_status(&monitor_client, &monitor_rpc)
                    .await
                    .unwrap_or((0, 0));
                tracing::info!(
                    blocks = now_block - start_block,
                    recent_block_txs = recent_txs,
                    block_tps = format!("{:.0}", recent_txs as f64 / dt.max(0.1)),
                    submitted = sent,
                    submit_err = monitor_stats.rpc_errors.load(Ordering::Relaxed),
                    pool_pending = pool.0,
                    "INGEST_MONITOR"
                );
                last_block = now_block;
                last_time = Instant::now();
            }
        }
    });

    // Duration guard
    let dur_stop = stop.clone();
    let dur_guard = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(duration_secs)).await;
        dur_stop.store(true, Ordering::Relaxed);
        write_bench_marker("ingest-end.ns");
        tracing::info!(duration_secs, "ingest duration reached");
    });

    // Spawn one TCP sender per endpoint with dynamic rate control
    let mut handles = Vec::new();
    let credit_probe_requested = ingest_credit_probe_requested();
    let extended_ack_requested = ingest_extended_ack_requested();
    for (idx, txs) in presigned.into_iter().enumerate() {
        if txs.is_empty() {
            continue;
        }
        let endpoint = endpoints[idx % endpoints.len()].clone();
        let rpc_url = rpc_urls[idx % rpc_urls.len()].clone();
        let rpc_client = client.clone();
        let stats = stats.clone();
        let stop = stop.clone();
        let bs = batch_size;
        let num_endpoints = endpoints.len().max(1) as u64;
        let per_ep_tps = if target_tps > 0 {
            (target_tps / num_endpoints).max(1)
        } else {
            0
        };
        let pacer = pacer_cfg.for_endpoint(idx, endpoints.len().max(1), bs);

        handles.push(tokio::spawn(async move {
            // Connect to ingest server
            let mut stream = match TcpStream::connect(&endpoint).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(endpoint, error = %e, "failed to connect to ingest server");
                    return;
                }
            };
            let _ = stream.set_nodelay(true);
            tracing::info!(
                endpoint,
                txs = txs.len(),
                batch_size = bs,
                per_ep_tps,
                pacer_soft_resume = pacer.soft_resume,
                pacer_soft_target = pacer.soft_target,
                pacer_hard_target = pacer.hard_target,
                pacer_pool_poll_ms = pacer_cfg.pool_poll_ms,
                "TCP ingest connected"
            );

            // Rate limiter: compute interval between batches
            let batch_interval = if per_ep_tps > 0 {
                let batches_per_sec = (per_ep_tps as f64 / bs as f64).ceil() as u64;
                Duration::from_micros(1_000_000 / batches_per_sec.max(1))
            } else {
                Duration::ZERO
            };

            let mut pool_gated = false;
            let mut gate_wait_ms = 0u64;
            let mut partial_batches = 0u64;
            let mut deferred_txs = 0u64;
            let mut zero_credit_acks = 0u64;
            let mut credit_probe_waits = 0u64;
            let mut credit_probe_wait_ms = 0u64;
            let mut credit_remaining = 0u64;
            let mut ack_mode = IngestAckMode::Unknown;

            // Index-based iteration for retry support
            let chunks: Vec<&[RawTxWithSender]> = txs.chunks(bs).collect();
            let mut chunk_idx = 0;
            let mut chunk_offset = 0usize;

            while chunk_idx < chunks.len() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let chunk = &chunks[chunk_idx][chunk_offset..];
                let batch_start = Instant::now();

                if credit_probe_requested
                    && ack_mode.supports_credit_probe()
                    && credit_remaining == 0
                {
                    if !pool_gated {
                        tracing::info!(endpoint, "waiting for server-side ingest credit");
                        pool_gated = true;
                    }
                    let wait_start = Instant::now();
                    match wait_for_ingest_credit(&mut stream, &mut ack_mode, extended_ack_requested)
                        .await
                    {
                        Ok(ack) => {
                            let waited_ms = wait_start.elapsed().as_millis() as u64;
                            gate_wait_ms += waited_ms;
                            credit_probe_wait_ms += waited_ms;
                            credit_probe_waits += 1;
                            credit_remaining = ack.credit_available;
                            if credit_remaining == 0 {
                                continue;
                            }
                            tracing::info!(
                                endpoint,
                                pool_pending = ack.pool_pending,
                                gate_wait_ms,
                                credit_available = ack.credit_available,
                                "pool gate: resumed injection"
                            );
                            pool_gated = false;
                            gate_wait_ms = 0;
                        }
                        Err(e) => {
                            tracing::warn!(endpoint, error = %e, "ingest credit wait failed");
                            break;
                        }
                    }
                }

                let send_len = if credit_probe_requested && ack_mode.supports_credit_probe() {
                    chunk.len().min(credit_remaining as usize)
                } else {
                    chunk.len()
                };
                if send_len == 0 {
                    credit_remaining = 0;
                    continue;
                }
                let send_chunk = &chunk[..send_len];

                // Build binary batch: [u32 num_txs] [u16 tx_len, tx_bytes, 20-byte sender] × n
                let num_txs = send_chunk.len() as u32;
                let total_size: usize = 4 + send_chunk
                    .iter()
                    .map(|(tx, _)| 2 + tx.len() + 20)
                    .sum::<usize>();
                let mut buf = Vec::with_capacity(total_size);
                buf.extend_from_slice(&num_txs.to_le_bytes());
                for (tx, sender) in send_chunk {
                    buf.extend_from_slice(&(tx.len() as u16).to_le_bytes());
                    buf.extend_from_slice(tx);
                    buf.extend_from_slice(sender);
                }

                // Send batch
                if let Err(e) = stream.write_all(&buf).await {
                    stats
                        .rpc_errors
                        .fetch_add(send_chunk.len() as u64, Ordering::Relaxed);
                    tracing::warn!(endpoint, error = %e, "TCP write failed");
                    break;
                }

                // Read ACK: legacy [accepted,pool_pending], extended
                // [accepted,pool_pending,consumed], or credit-probe
                // [accepted,pool_pending,consumed,credit_available].
                match read_ingest_ack(
                    &mut stream,
                    &mut ack_mode,
                    credit_probe_requested,
                    extended_ack_requested,
                )
                .await
                {
                    Ok(IngestAck {
                        accepted,
                        pool_pending,
                        consumed,
                        credit_available,
                    }) => {
                        let chunk_len = send_chunk.len() as u64;
                        let consumed = ack_consumed(
                            ack_mode,
                            &IngestAck {
                                accepted,
                                pool_pending,
                                consumed,
                                credit_available,
                            },
                            chunk_len,
                        );
                        if ack_mode.supports_credit_probe() {
                            credit_remaining = credit_remaining.saturating_sub(consumed);
                        }

                        if consumed == 0 && pool_pending > 0 {
                            if credit_probe_requested && ack_mode.supports_credit_probe() {
                                // Sender should switch to a lightweight credit probe instead of
                                // retrying the full batch or polling txpool_status over RPC.
                                zero_credit_acks += 1;
                                credit_remaining = credit_available;
                            } else {
                                // Legacy behavior: retry the same suffix after a short delay.
                                if !pool_gated {
                                    tracing::info!(
                                        endpoint,
                                        pool_pending,
                                        "pool credit exhausted: waiting for retry window"
                                    );
                                    pool_gated = true;
                                }
                                zero_credit_acks += 1;
                                let mut waited_for_window = false;
                                if pacer_cfg.pool_poll_ms > 0 {
                                    let (wait_ms, _pending_after) = wait_for_pool_window(
                                        &rpc_client,
                                        &rpc_url,
                                        &stop,
                                        &endpoint,
                                        pool_pending,
                                        pacer.soft_target,
                                        pacer_cfg.pool_poll_ms + pacer.jitter_ms,
                                    )
                                    .await;
                                    if wait_ms > 0 {
                                        gate_wait_ms += wait_ms;
                                        waited_for_window = true;
                                    }
                                }
                                if !waited_for_window {
                                    let gate_delay = pacer.delay_for(pool_pending, true);
                                    gate_wait_ms += gate_delay.as_millis() as u64;
                                    tokio::time::sleep(gate_delay).await;
                                }
                            }
                            continue; // retry same chunk_idx
                        }

                        if !ack_mode.supports_credit_probe() && pool_gated {
                            tracing::info!(
                                endpoint,
                                pool_pending,
                                gate_wait_ms,
                                "pool gate: resumed injection"
                            );
                            pool_gated = false;
                            gate_wait_ms = 0;
                        }

                        stats.sent.fetch_add(accepted, Ordering::Relaxed);
                        let rejected = consumed.saturating_sub(accepted);
                        if rejected > 0 {
                            stats.rpc_errors.fetch_add(rejected, Ordering::Relaxed);
                        }
                        if consumed < chunk_len {
                            partial_batches += 1;
                            deferred_txs += chunk_len - consumed;
                            chunk_offset += consumed as usize;
                        } else {
                            chunk_offset = chunks[chunk_idx].len();
                        }

                        let mut handled_window_wait = false;
                        if !ack_mode.supports_credit_probe()
                            && pacer_cfg.pool_poll_ms > 0
                            && per_ep_tps == 0
                            && pool_pending >= pacer.soft_target
                        {
                            let (wait_ms, pending_after) = wait_for_pool_window(
                                &rpc_client,
                                &rpc_url,
                                &stop,
                                &endpoint,
                                pool_pending,
                                pacer.soft_resume,
                                pacer_cfg.pool_poll_ms + pacer.jitter_ms,
                            )
                            .await;
                            if wait_ms > 0 {
                                handled_window_wait = true;
                                tracing::debug!(
                                    endpoint,
                                    wait_ms,
                                    pending_after,
                                    "pool pacer: window wait complete"
                                );
                            }
                        }

                        let mut delay = pacer.delay_for(pool_pending, false);
                        if !batch_interval.is_zero() {
                            let elapsed = batch_start.elapsed();
                            if elapsed < batch_interval {
                                let interval_delay = batch_interval - elapsed;
                                if interval_delay > delay {
                                    delay = interval_delay;
                                }
                            }
                        }
                        if handled_window_wait {
                            delay = Duration::ZERO;
                        }
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(endpoint, error = %e, "TCP ACK read failed");
                        break;
                    }
                }

                if chunk_offset >= chunks[chunk_idx].len() {
                    chunk_offset = 0;
                    chunk_idx += 1;
                }
            }

            // Send close signal
            let _ = stream.write_all(&0u32.to_le_bytes()).await;
            tracing::info!(
                endpoint,
                partial_batches,
                deferred_txs,
                zero_credit_acks,
                credit_probe_waits,
                credit_probe_wait_ms,
                "TCP ingest sender done"
            );
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    stop.store(true, Ordering::Relaxed);
    dur_guard.abort();
    monitor_handle.abort();

    let sent = stats.sent.load(Ordering::Relaxed);
    let elapsed = start.elapsed().as_secs_f64();
    tracing::info!(
        injection_tps = format!("{:.0}", sent as f64 / elapsed.max(1.0)),
        sent,
        errors = stats.rpc_errors.load(Ordering::Relaxed),
        duration = format!("{:.1}s", elapsed),
        "TCP injection complete"
    );
}

/// Send a wave of txs over a single TCP stream. Returns (accepted, errors).
async fn tcp_send_wave(
    stream: &mut TcpStream,
    txs: &[RawTxWithSender],
    batch_size: usize,
) -> (u64, u64) {
    let mut total_ok = 0u64;
    let mut total_err = 0u64;
    let credit_probe_requested = ingest_credit_probe_requested();
    let extended_ack_requested = ingest_extended_ack_requested();
    let mut ack_mode = IngestAckMode::Unknown;

    for chunk in txs.chunks(batch_size) {
        let mut offset = 0usize;
        while offset < chunk.len() {
            let suffix = &chunk[offset..];

            // Build binary batch: [u32 num_txs] [u16 tx_len, tx_bytes, 20-byte sender] × n
            let num_txs = suffix.len() as u32;
            let total_size: usize = 4 + suffix
                .iter()
                .map(|(tx, _)| 2 + tx.len() + 20)
                .sum::<usize>();
            let mut buf = Vec::with_capacity(total_size);
            buf.extend_from_slice(&num_txs.to_le_bytes());
            for (tx, sender) in suffix {
                buf.extend_from_slice(&(tx.len() as u16).to_le_bytes());
                buf.extend_from_slice(tx);
                buf.extend_from_slice(sender);
            }

            if let Err(e) = stream.write_all(&buf).await {
                total_err += suffix.len() as u64;
                tracing::warn!(error = %e, "TCP write failed in wave");
                return (total_ok, total_err);
            }

            match read_ingest_ack(
                stream,
                &mut ack_mode,
                credit_probe_requested,
                extended_ack_requested,
            )
            .await
            {
                Ok(ack) => {
                    total_ok += ack.accepted;
                    let consumed = ack_consumed(ack_mode, &ack, suffix.len() as u64);
                    let rejected = consumed.saturating_sub(ack.accepted);
                    if rejected > 0 {
                        total_err += rejected;
                    }
                    if consumed == 0 {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    offset += consumed as usize;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "TCP ACK read failed in wave");
                    total_err += suffix.len() as u64;
                    return (total_ok, total_err);
                }
            }
        }
    }

    (total_ok, total_err)
}

/// Synchronized TCP ingest: submit exactly `wave_cap` txs per wave,
/// wait for pool to drain, then submit the next wave.
///
/// When N42_DISABLE_TX_FORWARD=1: runs per-node independent async loops.
/// Each node independently: submit cap → poll own pool → drain → submit next.
/// This ensures each leader always has cap txs ready, with zero idle time.
///
/// When TX Forward enabled: global wave mode (submit cap/N to each, wait for all drain).
#[allow(clippy::too_many_arguments)]
async fn run_sync_ingest_mode(
    endpoints: &[String],
    presigned: Vec<Vec<RawTxWithSender>>,
    batch_size: usize,
    wave_cap: usize,
    rpc_urls: &[String],
    client: &reqwest::Client,
    start_block: u64,
    duration_secs: u64,
) {
    let num_eps = endpoints.len();
    let disable_forward = std::env::var("N42_DISABLE_TX_FORWARD")
        .map(|v| v == "1")
        .unwrap_or(false);
    let start = Instant::now();
    let deadline = Duration::from_secs(duration_secs);
    let stop = Arc::new(AtomicBool::new(false));

    if disable_forward {
        // === Per-node independent ingest mode ===
        // Each node gets its own async loop: submit cap → poll own pool → submit next.
        tracing::info!(
            wave_cap,
            num_eps,
            batch_size,
            per_node_cap = wave_cap,
            "SYNC_INGEST per-node mode (TX Forward OFF)"
        );

        // Shared stats for aggregation
        let global_sent = Arc::new(AtomicU64::new(0));
        let global_err = Arc::new(AtomicU64::new(0));
        let global_waves = Arc::new(AtomicU64::new(0));
        let global_drain_ms = Arc::new(AtomicU64::new(0));

        // Duration guard
        let dur_stop = stop.clone();
        let dur_guard = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(duration_secs)).await;
            dur_stop.store(true, Ordering::Relaxed);
        });

        // Convert presigned into per-endpoint owned data
        let mut ep_data: Vec<(String, String, Vec<RawTxWithSender>)> = Vec::new();
        for (idx, txs) in presigned.into_iter().enumerate() {
            if idx < num_eps {
                ep_data.push((endpoints[idx].clone(), rpc_urls[idx].clone(), txs));
            }
        }

        let mut handles = Vec::new();
        for (endpoint, rpc_url, txs) in ep_data {
            let stop = stop.clone();
            let client = client.clone();
            let g_sent = global_sent.clone();
            let g_err = global_err.clone();
            let g_waves = global_waves.clone();
            let g_drain = global_drain_ms.clone();
            let bs = batch_size;
            let cap = wave_cap;

            handles.push(tokio::spawn(async move {
                // Connect TCP
                let mut stream = match TcpStream::connect(&endpoint).await {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        s
                    }
                    Err(e) => {
                        tracing::error!(endpoint, error = %e, "per-node TCP connect failed");
                        return;
                    }
                };
                tracing::info!(endpoint, txs = txs.len(), cap, "per-node ingest started");

                let mut cursor = 0usize;

                // Wait for this node's pool to be ready
                for _ in 0..50 {
                    if let Ok((pending, _)) = get_txpool_status(&client, &rpc_url).await
                        && pending < 500
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }

                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }

                    // Check remaining txs
                    let remaining = txs.len() - cursor;
                    let take = remaining.min(cap);
                    if take == 0 {
                        tracing::info!(endpoint, "node txs exhausted");
                        break;
                    }

                    // Submit cap txs
                    let ingest_start = Instant::now();
                    let slice = &txs[cursor..cursor + take];
                    let (ok, err) = tcp_send_wave(&mut stream, slice, bs).await;
                    let ingest_ms = ingest_start.elapsed().as_millis() as u64;
                    cursor += take;
                    g_sent.fetch_add(ok, Ordering::Relaxed);
                    g_err.fetch_add(err, Ordering::Relaxed);

                    // Wait for this node's pool to drain
                    let drain_start = Instant::now();
                    loop {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Ok((pending, _)) = get_txpool_status(&client, &rpc_url).await
                            && pending < 500
                        {
                            break;
                        }
                        if drain_start.elapsed() > Duration::from_secs(30) {
                            tracing::warn!(endpoint, "per-node drain timeout");
                            break;
                        }
                    }
                    let drain_ms = drain_start.elapsed().as_millis() as u64;
                    let wave = g_waves.fetch_add(1, Ordering::Relaxed) + 1;
                    g_drain.fetch_add(drain_ms, Ordering::Relaxed);

                    let tps = ok as f64 / (drain_ms as f64 / 1000.0).max(0.001);
                    tracing::info!(
                        wave,
                        node = endpoint,
                        txs = ok,
                        err,
                        ingest_ms,
                        drain_ms,
                        view_tps = format!("{:.0}", tps),
                        "NODE_WAVE"
                    );
                }

                // Send close signal
                let _ = stream.write_all(&0u32.to_le_bytes()).await;
            }));
        }

        // Wait for all per-node tasks
        for h in handles {
            let _ = h.await;
        }
        dur_guard.abort();

        // Summary
        let elapsed = start.elapsed().as_secs_f64();
        let sent = global_sent.load(Ordering::Relaxed);
        let errors = global_err.load(Ordering::Relaxed);
        let waves = global_waves.load(Ordering::Relaxed);
        let drain_total = global_drain_ms.load(Ordering::Relaxed);

        tracing::info!("=== SYNC INGEST RESULT (per-node) ===");
        tracing::info!(
            waves,
            total_txs = sent,
            total_errors = errors,
            elapsed = format!("{:.1}s", elapsed),
            total_drain_ms = drain_total,
            avg_drain_ms = drain_total / waves.max(1),
            sustained_tps = format!(
                "{:.0}",
                sent as f64 / (drain_total as f64 / 1000.0).max(0.001)
            ),
            wall_tps = format!("{:.0}", sent as f64 / elapsed.max(1.0)),
            per_node_tps = format!("{:.0}", sent as f64 / elapsed.max(1.0) / num_eps as f64),
            "Complete"
        );
        return;
    }

    // === Global wave mode (TX Forward ON) ===
    let per_ep_cap = wave_cap / num_eps;

    // Establish persistent TCP connections to all endpoints
    let mut streams: Vec<Option<TcpStream>> = Vec::with_capacity(num_eps);
    for ep in endpoints {
        match TcpStream::connect(ep).await {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                tracing::info!(endpoint = ep, "sync-ingest TCP connected");
                streams.push(Some(s));
            }
            Err(e) => {
                tracing::error!(endpoint = ep, error = %e, "sync-ingest TCP connect failed");
                streams.push(None);
            }
        }
    }

    // Per-endpoint cursors
    let mut cursors: Vec<usize> = vec![0; num_eps];
    let mut wave_times: Vec<(u64, u64, u64)> = Vec::new();
    let mut wave_num = 0u64;
    let mut total_sent = 0u64;
    let mut total_err = 0u64;

    // Wait for pool to be empty before first wave
    for _ in 0..50 {
        if let Ok((pending, _)) = get_txpool_status(client, &rpc_urls[0]).await
            && pending < 500
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    tracing::info!(
        wave_cap,
        per_ep_cap,
        num_eps,
        batch_size,
        "SYNC_INJECT global wave mode (TX Forward ON)"
    );

    loop {
        if start.elapsed() >= deadline {
            break;
        }

        let mut wave_txs = 0usize;
        for (idx, cursor) in cursors.iter().enumerate() {
            let remaining = presigned[idx].len() - cursor;
            wave_txs += remaining.min(per_ep_cap);
        }
        if wave_txs == 0 {
            tracing::info!("all presigned txs exhausted");
            break;
        }

        let inject_start = Instant::now();
        let mut ep_ranges: Vec<(usize, usize)> = Vec::new();

        for idx in 0..num_eps {
            let cursor = cursors[idx];
            let remaining = presigned[idx].len() - cursor;
            let take = remaining.min(per_ep_cap);
            ep_ranges.push((cursor, cursor + take));
        }

        let mut wave_ok = 0u64;
        let mut wave_err = 0u64;

        for idx in 0..num_eps {
            let (start_cursor, end_cursor) = ep_ranges[idx];
            let take = end_cursor - start_cursor;
            if take == 0 {
                continue;
            }

            if let Some(ref mut stream) = streams[idx] {
                let slice = &presigned[idx][start_cursor..end_cursor];
                let (ok, err) = tcp_send_wave(stream, slice, batch_size).await;
                wave_ok += ok;
                wave_err += err;
            }
            cursors[idx] = end_cursor;
        }

        let inject_ms = inject_start.elapsed().as_millis() as u64;
        total_sent += wave_ok;
        total_err += wave_err;

        // Wait for pool drain
        let drain_start = Instant::now();
        let mut drain_pending = 0u64;

        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if let Ok((pending, _)) = get_txpool_status(client, &rpc_urls[0]).await {
                drain_pending = pending;
                if pending < 500 {
                    break;
                }
            }
            if drain_start.elapsed() > Duration::from_secs(30) {
                tracing::warn!(pending = drain_pending, "sync-ingest drain timeout");
                break;
            }
        }

        let drain_ms = drain_start.elapsed().as_millis() as u64;
        let total_ms = inject_start.elapsed().as_millis() as u64;
        wave_num += 1;

        let block = get_block_number(client, &rpc_urls[0]).await.unwrap_or(0);
        let tps = wave_ok as f64 / (drain_ms as f64 / 1000.0).max(0.001);

        tracing::info!(
            wave = wave_num,
            txs = wave_ok,
            err = wave_err,
            inject_ms,
            drain_ms,
            total_ms,
            block = block - start_block,
            pool_pending = drain_pending,
            view_tps = format!("{:.0}", tps),
            "SYNC_WAVE"
        );

        wave_times.push((inject_ms, drain_ms, wave_ok));
    }

    // Summary
    let elapsed = start.elapsed().as_secs_f64();
    let total_drain_ms: u64 = wave_times.iter().map(|(_, d, _)| *d).sum();
    let total_inject_ms: u64 = wave_times.iter().map(|(i, _, _)| *i).sum();
    let total_wave_txs: u64 = wave_times.iter().map(|(_, _, t)| *t).sum();

    let mut drain_times: Vec<u64> = wave_times.iter().map(|(_, d, _)| *d).collect();
    drain_times.sort();
    let n = drain_times.len();

    if n > 0 {
        let p50 = drain_times[n / 2];
        let p95 = drain_times[((n as f64 * 0.95) as usize).min(n - 1)];
        let avg = total_drain_ms / n as u64;
        let sustained_tps = total_wave_txs as f64 / (total_drain_ms as f64 / 1000.0).max(0.001);

        tracing::info!("=== SYNC INGEST RESULT ===");
        tracing::info!(
            waves = n,
            total_txs = total_sent,
            total_errors = total_err,
            elapsed = format!("{:.1}s", elapsed),
            total_inject_ms,
            total_drain_ms,
            drain_avg_ms = avg,
            drain_p50_ms = p50,
            drain_p95_ms = p95,
            drain_min_ms = drain_times[0],
            drain_max_ms = drain_times[n - 1],
            sustained_tps = format!("{:.0}", sustained_tps),
            wall_tps = format!("{:.0}", total_sent as f64 / elapsed.max(1.0)),
            "Complete"
        );
    } else {
        tracing::warn!("No waves completed");
    }
}

/// Send pre-signed transactions with rate limiting.
#[allow(clippy::too_many_arguments)]
async fn run_presign_send(
    presigned: Vec<Vec<String>>,
    rpc_urls: &[String],
    client: &reqwest::Client,
    stats: &Arc<Stats>,
    semaphore: &Arc<Semaphore>,
    batch_size: usize,
    target_tps: u64,
    max_pool: u64,
    resume_pool: u64,
    stop: &Arc<AtomicBool>,
) {
    let bp_active = Arc::new(AtomicBool::new(false));
    let bp_monitor = spawn_backpressure_monitor(
        client.clone(),
        rpc_urls[0].clone(),
        bp_active.clone(),
        max_pool,
        resume_pool,
        stats.clone(),
        stop.clone(),
    );

    let num_rpcs = presigned.len();
    let per_rpc_tps = if target_tps > 0 {
        (target_tps / num_rpcs as u64).max(1)
    } else {
        0
    };

    let mut handles = Vec::new();
    for (rpc_idx, txs) in presigned.into_iter().enumerate() {
        if txs.is_empty() {
            continue;
        }
        let rpc_url = rpc_urls[rpc_idx].clone();
        let client = client.clone();
        let stats = stats.clone();
        let semaphore = semaphore.clone();
        let bp_active = bp_active.clone();
        let stop = stop.clone();
        let bs = batch_size;

        // Rate limiter per RPC
        let batch_interval = if per_rpc_tps > 0 {
            let batches_per_sec = (per_rpc_tps as f64 / bs as f64).ceil() as u64;
            Some(Duration::from_secs_f64(1.0 / batches_per_sec.max(1) as f64))
        } else {
            None
        };

        tracing::info!(
            rpc_idx,
            txs = txs.len(),
            batch_size = bs,
            per_rpc_tps,
            batch_interval_ms = batch_interval.map(|d| d.as_millis() as u64).unwrap_or(0),
            "presign sender starting"
        );

        handles.push(tokio::spawn(async move {
            let mut last_send = Instant::now();
            for chunk in txs.chunks(bs) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                // Respect backpressure
                while bp_active.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }

                // Rate limiting
                if let Some(interval) = batch_interval {
                    let since_last = last_send.elapsed();
                    if since_last < interval {
                        tokio::time::sleep(interval - since_last).await;
                    }
                }
                last_send = Instant::now();

                let permit = semaphore.clone().acquire_owned().await.unwrap();
                let client_clone = client.clone();
                let stats_clone = stats.clone();
                let rpc_url_clone = rpc_url.clone();
                let batch: Vec<String> = chunk.to_vec();

                tokio::spawn(async move {
                    let result = send_batch(&client_clone, &rpc_url_clone, &batch).await;
                    stats_clone
                        .sent
                        .fetch_add(result.ok as u64, Ordering::Relaxed);
                    stats_clone
                        .rpc_errors
                        .fetch_add(result.rpc_error as u64, Ordering::Relaxed);
                    stats_clone
                        .http_errors
                        .fetch_add(result.http_error as u64, Ordering::Relaxed);
                    stats_clone
                        .rpc_latency_ns
                        .fetch_add(result.latency.as_nanos() as u64, Ordering::Relaxed);
                    stats_clone
                        .rpc_latency_count
                        .fetch_add(1, Ordering::Relaxed);
                    drop(permit);
                });
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    bp_monitor.abort();

    // Wait for in-flight requests
    tokio::time::sleep(Duration::from_millis(2000)).await;
}

/// Wave mode: submit exactly `wave_cap` txs, wait for new block, repeat.
/// Keeps pool_pending ≈ cap, preventing pool overload and ensuring fast builds.
#[allow(clippy::too_many_arguments)]
async fn run_wave_mode(
    presigned: Vec<Vec<String>>,
    rpc_urls: &[String],
    client: &reqwest::Client,
    stats: &Arc<Stats>,
    semaphore: &Arc<Semaphore>,
    batch_size: usize,
    wave_cap: usize,
    duration: Duration,
) {
    let num_rpcs = presigned.len();
    let per_rpc_cap = wave_cap / num_rpcs;

    // Flatten into per-RPC cursors
    let mut cursors: Vec<usize> = vec![0; num_rpcs];
    let start = Instant::now();
    let mut wave_num = 0u64;
    let mut last_block = get_block_number(client, &rpc_urls[0]).await.unwrap_or(0);

    tracing::info!(
        wave_cap,
        per_rpc_cap,
        num_rpcs,
        batch_size,
        "wave mode starting"
    );

    loop {
        if start.elapsed() >= duration {
            break;
        }

        // Check if we have enough txs left
        let mut have_txs = false;
        for (rpc_idx, cursor) in cursors.iter().enumerate() {
            if *cursor < presigned[rpc_idx].len() {
                have_txs = true;
                break;
            }
        }
        if !have_txs {
            tracing::info!("all presigned txs exhausted");
            break;
        }

        let wave_start = Instant::now();

        // Send one wave: per_rpc_cap txs to each RPC, in parallel
        let mut inject_handles = Vec::new();
        let mut wave_total = 0usize;

        for rpc_idx in 0..num_rpcs {
            let cursor = cursors[rpc_idx];
            let remaining = presigned[rpc_idx].len() - cursor;
            let take = remaining.min(per_rpc_cap);
            if take == 0 {
                continue;
            }
            wave_total += take;
            let end = cursor + take;
            cursors[rpc_idx] = end;

            // Fire ALL batches in parallel (not sequential) for max injection speed
            for chunk in presigned[rpc_idx][cursor..end].chunks(batch_size) {
                let rpc_url = rpc_urls[rpc_idx].clone();
                let client = client.clone();
                let sem = semaphore.clone();
                let batch: Vec<String> = chunk.to_vec();

                inject_handles.push(tokio::spawn(async move {
                    let permit = sem.acquire_owned().await.unwrap();
                    let result = send_batch(&client, &rpc_url, &batch).await;
                    drop(permit);
                    (result.ok as u64, result.rpc_error as u64)
                }));
            }
        }

        // Wait for all injection to complete
        let mut wave_ok = 0u64;
        let mut wave_err = 0u64;
        for h in inject_handles {
            if let Ok((ok, err)) = h.await {
                wave_ok += ok;
                wave_err += err;
            }
        }
        stats.sent.fetch_add(wave_ok, Ordering::Relaxed);
        stats.rpc_errors.fetch_add(wave_err, Ordering::Relaxed);

        let inject_ms = wave_start.elapsed().as_millis() as u64;

        // Wait for new block
        let wait_start = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if let Ok(bn) = get_block_number(client, &rpc_urls[0]).await
                && bn > last_block
            {
                last_block = bn;
                break;
            }
            if wait_start.elapsed() > Duration::from_secs(30) {
                tracing::warn!("wave timeout waiting for new block");
                break;
            }
        }

        let wait_ms = wait_start.elapsed().as_millis() as u64;
        let total_ms = wave_start.elapsed().as_millis() as u64;
        wave_num += 1;

        // Get pool status
        let (pending, queued) = get_txpool_status(client, &rpc_urls[0])
            .await
            .unwrap_or((0, 0));

        tracing::info!(
            wave = wave_num,
            txs = wave_total,
            ok = wave_ok,
            err = wave_err,
            inject_ms,
            wait_ms,
            total_ms,
            block = last_block,
            pool_pending = pending,
            pool_queued = queued,
            tps = format!(
                "{:.0}",
                wave_total as f64 / (total_ms as f64 / 1000.0).max(0.001)
            ),
            "WAVE"
        );
    }
}

/// Run test with parallel senders (one per RPC endpoint).
#[allow(clippy::too_many_arguments)]
async fn run_test(
    accounts: &[Arc<TestAccount>],
    targets: &[Address],
    rpc_urls: &[String],
    client: &reqwest::Client,
    stats: &Arc<Stats>,
    semaphore: &Arc<Semaphore>,
    target_tps: u64,
    batch_size: usize,
    accounts_per_batch: usize,
    erc20_ratio: u8,
    duration: Duration,
    max_pool: u64,
    resume_pool: u64,
    stop: &Arc<AtomicBool>,
) {
    let num_rpcs = rpc_urls.len();
    let partitions = partition_by_rpc(accounts, num_rpcs);

    // Per-RPC TPS target (divide evenly)
    let per_rpc_tps = if target_tps > 0 {
        (target_tps / num_rpcs as u64).max(1)
    } else {
        0
    };

    // Per-RPC accounts_per_batch: use as many accounts as possible per batch
    // to minimize txs-per-account (reducing nonce gap damage).
    // Each sender has its own partition, so accounts_per_batch is NOT divided by num_rpcs.
    let per_rpc_apb =
        |partition_size: usize| -> usize { accounts_per_batch.min(partition_size).max(1) };

    // Shared backpressure flag
    let bp_active = Arc::new(AtomicBool::new(false));
    let bp_monitor = spawn_backpressure_monitor(
        client.clone(),
        rpc_urls[0].clone(),
        bp_active.clone(),
        max_pool,
        resume_pool,
        stats.clone(),
        stop.clone(),
    );

    // Spawn sender tasks
    let mut handles = Vec::new();
    for (rpc_idx, partition) in partitions.into_iter().enumerate() {
        if partition.is_empty() {
            continue;
        }
        let apb = per_rpc_apb(partition.len());
        tracing::info!(
            rpc_idx,
            accounts = partition.len(),
            apb,
            per_rpc_tps,
            batch_size,
            "spawning sender"
        );

        handles.push(tokio::spawn(sender_loop(
            rpc_idx,
            partition,
            targets.to_vec(),
            rpc_urls[rpc_idx].clone(),
            client.clone(),
            stats.clone(),
            semaphore.clone(),
            per_rpc_tps,
            batch_size,
            apb,
            erc20_ratio,
            duration,
            bp_active.clone(),
            stop.clone(),
        )));
    }

    // Wait for all senders to finish
    for h in handles {
        let _ = h.await;
    }

    bp_monitor.abort();

    // Wait for in-flight requests
    tokio::time::sleep(Duration::from_millis(500)).await;
}

fn spawn_reporter(
    stats: Arc<Stats>,
    client: reqwest::Client,
    rpc_url: String,
    start: Instant,
    sb: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            let sent = stats.sent.load(Ordering::Relaxed);
            let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
            let http_err = stats.http_errors.load(Ordering::Relaxed);
            let elapsed = start.elapsed().as_secs_f64();
            let block = get_block_number(&client, &rpc_url).await.unwrap_or(0);
            let blocks = block.saturating_sub(sb);

            let pool = get_txpool_status(&client, &rpc_url).await.unwrap_or((0, 0));
            let bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed);
            let bp_ms = stats.backpressure_ms.load(Ordering::Relaxed);
            let resyncs = stats.nonce_resyncs.load(Ordering::Relaxed);

            tracing::info!(
                sent,
                rpc_err,
                http_err,
                elapsed = format!("{:.0}s", elapsed),
                effective_tps = format!("{:.1}", sent as f64 / elapsed.max(1.0)),
                block,
                blocks,
                avg_tx_per_block = sent.checked_div(blocks).unwrap_or(0),
                rpc_lat_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
                sign_us = format!("{:.1}", stats.avg_sign_us()),
                pool_pending = pool.0,
                pool_queued = pool.1,
                bp_pauses,
                bp_ms,
                resyncs,
                "STATS"
            );
        }
    })
}

/// Detailed per-block analysis with timestamps for accurate TPS
async fn analyze_blocks(client: &reqwest::Client, rpc_url: &str, start_block: u64, end_block: u64) {
    if end_block <= start_block {
        return;
    }

    let block_count = end_block - start_block;
    let analysis_start = if block_count > 50 {
        end_block - 50
    } else {
        start_block
    };
    let actual_count = end_block - analysis_start;

    let mut blocks = Vec::new();
    for b in (analysis_start + 1)..=end_block {
        if let Ok(info) = get_block_info(client, rpc_url, b).await {
            blocks.push(info);
        }
    }

    if blocks.len() < 2 {
        return;
    }

    let mut total_tx = 0u64;
    let mut total_gas_used = 0u64;
    let mut max_tx = 0u64;
    let mut max_block_tps = 0.0f64;
    let mut block_times = Vec::new();
    let mut block_tps_values = Vec::new();

    for i in 0..blocks.len() {
        total_tx += blocks[i].tx_count;
        total_gas_used += blocks[i].gas_used;
        max_tx = max_tx.max(blocks[i].tx_count);

        if i > 0 {
            let dt = blocks[i].timestamp.saturating_sub(blocks[i - 1].timestamp);
            if dt > 0 {
                let tps = blocks[i].tx_count as f64 / dt as f64;
                block_tps_values.push(tps);
                max_block_tps = max_block_tps.max(tps);
                block_times.push(dt);
            }
        }
    }

    let avg_block_time = if !block_times.is_empty() {
        block_times.iter().sum::<u64>() as f64 / block_times.len() as f64
    } else {
        0.0
    };

    let avg_block_tps = if !block_tps_values.is_empty() {
        block_tps_values.iter().sum::<f64>() / block_tps_values.len() as f64
    } else {
        0.0
    };

    block_tps_values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50_tps = if !block_tps_values.is_empty() {
        block_tps_values[block_tps_values.len() / 2]
    } else {
        0.0
    };
    let p95_idx = ((block_tps_values.len() as f64 * 0.95) as usize)
        .min(block_tps_values.len().saturating_sub(1));
    let p95_tps = if !block_tps_values.is_empty() {
        block_tps_values[p95_idx]
    } else {
        0.0
    };

    let avg_gas_limit = if !blocks.is_empty() {
        blocks.iter().map(|b| b.gas_limit).sum::<u64>() / blocks.len() as u64
    } else {
        0
    };
    let avg_gas_used = total_gas_used / actual_count.max(1);
    let gas_util = if avg_gas_limit > 0 {
        (avg_gas_used as f64 / avg_gas_limit as f64) * 100.0
    } else {
        0.0
    };

    let time_span = blocks.last().unwrap().timestamp - blocks.first().unwrap().timestamp;
    let overall_tps = if time_span > 0 {
        total_tx as f64 / time_span as f64
    } else {
        0.0
    };

    tracing::info!(
        blocks = actual_count,
        total_tx,
        avg_block_time = format!("{:.1}s", avg_block_time),
        overall_tps = format!("{:.1}", overall_tps),
        avg_block_tps = format!("{:.1}", avg_block_tps),
        p50_tps = format!("{:.1}", p50_tps),
        p95_tps = format!("{:.1}", p95_tps),
        max_block_tps = format!("{:.1}", max_block_tps),
        max_tx_in_block = max_tx,
        avg_gas_used,
        gas_limit = avg_gas_limit,
        gas_utilization = format!("{:.1}%", gas_util),
        "BLOCK_ANALYSIS"
    );

    // Print top 5 blocks by TPS
    let mut block_with_tps: Vec<(u64, u64, f64, u64, u64)> = Vec::new();
    for i in 1..blocks.len() {
        let dt = blocks[i].timestamp.saturating_sub(blocks[i - 1].timestamp);
        if dt > 0 {
            let tps = blocks[i].tx_count as f64 / dt as f64;
            block_with_tps.push((
                blocks[i].number,
                blocks[i].tx_count,
                tps,
                blocks[i].gas_used,
                blocks[i].gas_limit,
            ));
        }
    }
    block_with_tps.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    for (i, (num, txs, tps, gas_used, gas_limit)) in block_with_tps.iter().take(5).enumerate() {
        let util = if *gas_limit > 0 {
            (*gas_used as f64 / *gas_limit as f64) * 100.0
        } else {
            0.0
        };
        tracing::info!(
            rank = i + 1,
            block = num,
            txs,
            tps = format!("{:.1}", tps),
            gas_used,
            gas_limit,
            gas_util = format!("{:.1}%", util),
            "TOP_BLOCK"
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    if cli.batch_transfer_bench {
        return run_batch_transfer_bench(
            cli.batch_transfer_senders,
            cli.batch_transfer_per_sender,
            cli.batch_transfer_iters,
            cli.batch_transfer_recover_samples,
        );
    }

    let rpc_urls: Vec<String> = cli.rpc.split(',').map(|s| s.trim().to_string()).collect();

    tracing::info!("=== N42 TPS Stress Test v10 (Burst Mode + Optimized Submission) ===");
    tracing::info!(
        target_tps = cli.target_tps,
        duration = cli.duration,
        accounts = cli.accounts,
        batch_size = cli.batch_size,
        accounts_per_batch = cli.accounts_per_batch,
        erc20_ratio = cli.erc20_ratio,
        concurrency = cli.concurrency,
        max_pool = cli.max_pool,
        resume_pool = cli.resume_pool,
        burst = cli.burst,
        rpc_count = rpc_urls.len(),
        "Configuration"
    );

    // Force HTTP/1.1 to avoid HTTP/2 single-connection multiplexing bottleneck.
    // With HTTP/1.1, reqwest opens multiple TCP connections per host,
    // allowing true parallel batch processing on the server side.
    let client = reqwest::Client::builder()
        .http1_only()
        .pool_max_idle_per_host(cli.concurrency)
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()?;

    eyre::ensure!(
        cli.accounts > 0 && cli.accounts <= 100_000,
        "accounts must be 1..=100000"
    );
    let mut accounts = create_accounts(cli.accounts, rpc_urls.len());
    let targets: Vec<Address> = if let Some(path) = &cli.recipients_file {
        let raw = std::fs::read(path)?;
        let targets = serde_json::from_slice::<Vec<Address>>(&raw)?;
        configure_recipients(&mut accounts, &targets)?;
        tracing::info!(path, recipients = targets.len(), recipients_blake3 = %blake3::hash(&raw), sender_stride = accounts.len(), "Recipient mapping: (nonce * total_senders + global_sender_index) modulo recipients");
        targets
    } else {
        accounts.iter().map(|a| a.address).collect()
    };
    let semaphore = Arc::new(Semaphore::new(cli.concurrency));
    let stop = Arc::new(AtomicBool::new(false));

    if let Some(path) = &cli.presign_genesis {
        validate_presign_genesis(
            path,
            &accounts,
            &targets,
            if cli.presign > 0 {
                cli.presign
            } else {
                5_000_000
            },
            cli.erc20_ratio,
        )?;
    } else if cli.presign_load.is_none() {
        sync_nonces_parallel(&accounts, &rpc_urls, &client).await?;
    }

    // === Pre-sign save mode: sign and save to file, then exit ===
    if let Some(ref save_path) = cli.presign_save {
        let total = if cli.presign > 0 {
            cli.presign
        } else {
            5_000_000
        };
        tracing::info!("=== N42 Pre-sign Save Mode ===");
        presign_and_save(
            &accounts,
            &targets,
            total,
            rpc_urls.len(),
            cli.erc20_ratio,
            save_path,
        )?;
        return Ok(());
    }

    // === Binary TCP ingest mode ===
    if let Some(ref ingest_endpoints) = cli.ingest {
        let load_path = cli
            .presign_load
            .as_ref()
            .ok_or_else(|| eyre::eyre!("--ingest requires --presign-load"))?;
        let endpoints: Vec<String> = ingest_endpoints
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();

        tracing::info!("=== N42 BINARY TCP INGEST MODE ===");
        tracing::info!(endpoints = endpoints.len(), "TCP ingest endpoints");

        let presigned = load_presigned_binary(load_path, endpoints.len())?;

        let start_block = get_block_number(&client, &rpc_urls[0]).await?;
        if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
            tracing::info!(
                block = start_block,
                gas_limit = info.gas_limit,
                gas_limit_M = info.gas_limit / 1_000_000,
                "Chain active"
            );
        }

        if cli.wave > 0 {
            let sync_continuous_env = std::env::var("N42_SYNC_INGEST_CONTINUOUS")
                .map(|v| {
                    v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
                })
                .unwrap_or(false);
            if cli.sync_ingest_mode == SyncIngestMode::PerNodeContinuous || sync_continuous_env {
                let disable_forward = std::env::var("N42_DISABLE_TX_FORWARD")
                    .map(|v| v == "1")
                    .unwrap_or(false);
                if !disable_forward {
                    tracing::warn!(
                        "per-node-continuous mode is intended for N42_DISABLE_TX_FORWARD=1"
                    );
                }
                tracing::info!(
                    wave = cli.wave,
                    duration_secs = cli.duration,
                    "=== CONTINUOUS TCP INGEST MODE (no wave drain) ==="
                );

                let stats = Arc::new(Stats::new());
                stats.start_block.store(start_block, Ordering::Relaxed);
                run_ingest_mode(
                    &endpoints,
                    presigned,
                    cli.batch_size,
                    cli.target_tps,
                    IngestPacerConfig {
                        soft_resume: cli.ingest_soft_resume,
                        soft_target: cli.ingest_soft_target,
                        hard_target: cli.ingest_hard_target,
                        hard_cap: cli.ingest_hard_cap,
                        target_spread: cli.ingest_target_spread,
                        pool_poll_ms: cli.ingest_pool_poll_ms,
                    },
                    &stats,
                    &rpc_urls,
                    &client,
                    start_block,
                    cli.duration,
                )
                .await;

                let final_block = get_block_number(&client, &rpc_urls[0]).await?;
                analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;
                return Ok(());
            }

            // Synchronized TCP ingest: wave_cap txs per wave, wait for pool drain
            tracing::info!("=== SYNC TCP INGEST MODE (wave={}) ===", cli.wave);

            run_sync_ingest_mode(
                &endpoints,
                presigned,
                cli.batch_size,
                cli.wave as usize,
                &rpc_urls,
                &client,
                start_block,
                cli.duration,
            )
            .await;

            let final_block = get_block_number(&client, &rpc_urls[0]).await?;
            analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;
            return Ok(());
        }

        let stats = Arc::new(Stats::new());
        stats.start_block.store(start_block, Ordering::Relaxed);

        run_ingest_mode(
            &endpoints,
            presigned,
            cli.batch_size,
            cli.target_tps,
            IngestPacerConfig {
                soft_resume: cli.ingest_soft_resume,
                soft_target: cli.ingest_soft_target,
                hard_target: cli.ingest_hard_target,
                hard_cap: cli.ingest_hard_cap,
                target_spread: cli.ingest_target_spread,
                pool_poll_ms: cli.ingest_pool_poll_ms,
            },
            &stats,
            &rpc_urls,
            &client,
            start_block,
            cli.duration,
        )
        .await;

        // Wait for pool drain
        tracing::info!("Waiting for pending pool to drain...");
        let drain_start = Instant::now();
        loop {
            if drain_start.elapsed() > Duration::from_secs(120) {
                tracing::warn!("Pool drain timeout (120s)");
                break;
            }
            if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                if pending < 500 {
                    tracing::info!(
                        pending,
                        queued,
                        drain_ms = drain_start.elapsed().as_millis(),
                        "Pool drained"
                    );
                    break;
                }
                tracing::info!(pending, queued, "Draining...");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        let final_block = get_block_number(&client, &rpc_urls[0]).await?;
        analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;

        return Ok(());
    }

    // === Burst mode: pre-sign N txs, then send at the configured maximum rate ===
    if cli.burst > 0 {
        tracing::info!("=== N42 BURST MODE v10 ===");
        tracing::info!(
            total_txs = cli.burst,
            accounts = cli.accounts,
            batch_size = cli.batch_size,
            rpcs = rpc_urls.len(),
            "Pre-signing transactions (all CPU cores)..."
        );

        let presigned = presign_all(
            &accounts,
            &targets,
            cli.burst,
            rpc_urls.len(),
            cli.erc20_ratio,
        );

        let start_block = get_block_number(&client, &rpc_urls[0]).await?;
        if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
            tracing::info!(
                block = start_block,
                gas_limit = info.gas_limit,
                gas_limit_M = info.gas_limit / 1_000_000,
                max_eth_transfers = info.gas_limit / TRANSFER_GAS,
                "Chain active"
            );
        }

        let stats = Arc::new(Stats::new());
        stats.start_block.store(start_block, Ordering::Relaxed);
        let start = Instant::now();

        // Real-time block TPS monitor (every 2s)
        let monitor_client = client.clone();
        let monitor_rpc = rpc_urls[0].clone();
        let monitor_stats = stats.clone();
        let monitor_stop = stop.clone();
        let monitor_start_block = start_block;
        let monitor_handle = tokio::spawn(async move {
            let mut last_block = monitor_start_block;
            let mut last_time = Instant::now();
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.tick().await; // skip first immediate tick
            loop {
                interval.tick().await;
                if monitor_stop.load(Ordering::Relaxed) {
                    break;
                }
                let now_block = get_block_number(&monitor_client, &monitor_rpc)
                    .await
                    .unwrap_or(last_block);
                if now_block > last_block {
                    // Fetch latest blocks for real-time TPS
                    let mut recent_txs = 0u64;
                    let check_from = if now_block > last_block + 5 {
                        now_block - 5
                    } else {
                        last_block
                    };
                    for b in (check_from + 1)..=now_block {
                        if let Ok(info) = get_block_info(&monitor_client, &monitor_rpc, b).await {
                            recent_txs += info.tx_count;
                        }
                    }
                    let dt = last_time.elapsed().as_secs_f64();
                    let sent = monitor_stats.sent.load(Ordering::Relaxed);
                    let rpc_err = monitor_stats.rpc_errors.load(Ordering::Relaxed);
                    let pool = get_txpool_status(&monitor_client, &monitor_rpc)
                        .await
                        .unwrap_or((0, 0));

                    tracing::info!(
                        blocks = now_block - monitor_start_block,
                        recent_block_txs = recent_txs,
                        block_tps = format!("{:.0}", recent_txs as f64 / dt.max(0.1)),
                        submitted = sent,
                        submit_err = rpc_err,
                        submit_tps = format!(
                            "{:.0}",
                            sent as f64 / start.elapsed().as_secs_f64().max(0.1)
                        ),
                        pool_pending = pool.0,
                        pool_queued = pool.1,
                        "BURST_MONITOR"
                    );
                    last_block = now_block;
                    last_time = Instant::now();
                }
            }
        });

        // Burst send: use target_tps for rate limiting (0 = unlimited)
        let blast_tps = cli.target_tps;
        if blast_tps > 0 {
            tracing::info!(target_tps = blast_tps, "Burst mode with rate limiting");
        } else {
            tracing::info!("Burst mode with no rate limiting");
        }
        stop.store(false, Ordering::Relaxed);

        // Auto-stop after --duration seconds (if the burst batch is large enough)
        let duration_stop = stop.clone();
        let duration_secs = cli.duration;
        let duration_guard = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(duration_secs)).await;
            duration_stop.store(true, Ordering::Relaxed);
            tracing::info!(duration_secs, "burst duration reached, stopping send loop");
        });

        run_presign_send(
            presigned,
            &rpc_urls,
            &client,
            &stats,
            &semaphore,
            cli.batch_size,
            blast_tps,
            cli.max_pool,
            cli.resume_pool,
            &stop,
        )
        .await;

        duration_guard.abort();

        stop.store(true, Ordering::Relaxed);
        monitor_handle.abort();

        let sent = stats.sent.load(Ordering::Relaxed);
        let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
        let http_err = stats.http_errors.load(Ordering::Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        let end_block = get_block_number(&client, &rpc_urls[0]).await?;
        let blocks = end_block - start_block;

        tracing::info!("=== BURST SEND COMPLETE ===");
        tracing::info!(
            submit_tps = format!("{:.0}", sent as f64 / elapsed.max(1.0)),
            sent,
            rpc_err,
            http_err,
            blocks,
            duration = format!("{:.1}s", elapsed),
            avg_rpc_latency_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
            bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed),
            "Send phase done, waiting for pool drain..."
        );

        // Wait for pool drain
        let drain_start = Instant::now();
        loop {
            if drain_start.elapsed() > Duration::from_secs(120) {
                tracing::warn!("Pool drain timeout (120s)");
                break;
            }
            if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                if pending < 500 {
                    tracing::info!(
                        pending,
                        queued,
                        drain_ms = drain_start.elapsed().as_millis(),
                        "Pool drained"
                    );
                    break;
                }
                tracing::info!(pending, queued, "Draining...");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        let final_block = get_block_number(&client, &rpc_urls[0]).await?;
        let total_blocks = final_block - start_block;
        let total_elapsed = start.elapsed().as_secs_f64();

        tracing::info!("=== BURST RESULT ===");
        tracing::info!(
            total_txs = sent,
            total_blocks,
            total_time = format!("{:.1}s", total_elapsed),
            sustained_tps = format!("{:.0}", sent as f64 / total_elapsed.max(1.0)),
            avg_tx_per_block = sent / total_blocks.max(1),
            "Summary"
        );

        analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;

        return Ok(());
    }

    // === Wave mode: synchronized submission, one wave per block ===
    if cli.wave > 0 {
        let load_path = cli
            .presign_load
            .as_ref()
            .ok_or_else(|| eyre::eyre!("--wave requires --presign-load"))?;
        tracing::info!("=== N42 Wave Mode: cap={} ===", cli.wave);
        let presigned = load_presigned(load_path)?;

        let start_block = get_block_number(&client, &rpc_urls[0]).await?;
        if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
            tracing::info!(
                block = start_block,
                gas_limit = info.gas_limit,
                gas_limit_M = info.gas_limit / 1_000_000,
                "Chain active"
            );
        }

        let stats = Arc::new(Stats::new());
        stats.start_block.store(start_block, Ordering::Relaxed);
        let start = Instant::now();

        let reporter = spawn_reporter(
            stats.clone(),
            client.clone(),
            rpc_urls[0].clone(),
            start,
            start_block,
        );

        run_wave_mode(
            presigned,
            &rpc_urls,
            &client,
            &stats,
            &semaphore,
            cli.batch_size,
            cli.wave as usize,
            Duration::from_secs(cli.duration),
        )
        .await;

        reporter.abort();

        let sent = stats.sent.load(Ordering::Relaxed);
        let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        let end_block = get_block_number(&client, &rpc_urls[0]).await?;
        let blocks = end_block - start_block;

        tracing::info!("=== WAVE RESULT ===");
        tracing::info!(
            total_txs = sent,
            total_blocks = blocks,
            total_time = format!("{:.1}s", elapsed),
            overall_tps = format!("{:.0}", sent as f64 / elapsed.max(1.0)),
            avg_tx_per_block = sent / blocks.max(1),
            rpc_err,
            "Complete"
        );

        // Wait for pool drain
        tracing::info!("Waiting for pending pool to drain...");
        let drain_start = Instant::now();
        loop {
            if drain_start.elapsed() > Duration::from_secs(120) {
                tracing::warn!("Pool drain timeout (120s)");
                break;
            }
            if let Ok((pending, _)) = get_txpool_status(&client, &rpc_urls[0]).await
                && pending < 500
            {
                tracing::info!(
                    pending,
                    drain_ms = drain_start.elapsed().as_millis(),
                    "Pool drained"
                );
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        let final_block = get_block_number(&client, &rpc_urls[0]).await?;
        analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;

        return Ok(());
    }

    // === Pre-sign load mode: load from file and send at high rate ===
    if let Some(ref load_path) = cli.presign_load {
        tracing::info!("=== N42 Pre-sign Load + High-Rate Send Mode ===");
        let presigned = load_presigned(load_path)?;

        let start_block = get_block_number(&client, &rpc_urls[0]).await?;
        if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
            tracing::info!(
                block = start_block,
                gas_limit = info.gas_limit,
                gas_limit_M = info.gas_limit / 1_000_000,
                "Chain active"
            );
        }

        let stats = Arc::new(Stats::new());
        stats.start_block.store(start_block, Ordering::Relaxed);
        let start = Instant::now();

        let reporter = spawn_reporter(
            stats.clone(),
            client.clone(),
            rpc_urls[0].clone(),
            start,
            start_block,
        );

        stop.store(false, Ordering::Relaxed);
        run_presign_send(
            presigned,
            &rpc_urls,
            &client,
            &stats,
            &semaphore,
            cli.batch_size,
            cli.target_tps,
            cli.max_pool,
            cli.resume_pool,
            &stop,
        )
        .await;

        reporter.abort();

        let sent = stats.sent.load(Ordering::Relaxed);
        let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
        let http_err = stats.http_errors.load(Ordering::Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        let end_block = get_block_number(&client, &rpc_urls[0]).await?;
        let blocks = end_block - start_block;

        tracing::info!("=== PRE-SIGN LOAD RESULT ===");
        tracing::info!(
            effective_tps = format!("{:.1}", sent as f64 / elapsed.max(1.0)),
            submit_tps = format!("{:.1}", (sent + rpc_err) as f64 / elapsed.max(1.0)),
            sent,
            rpc_err,
            http_err,
            blocks,
            avg_tx_per_block = sent / blocks.max(1),
            duration = format!("{:.1}s", elapsed),
            avg_rpc_latency_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
            bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed),
            bp_total_ms = stats.backpressure_ms.load(Ordering::Relaxed),
            "Complete"
        );

        // Wait for pool drain
        tracing::info!("Waiting for pending pool to drain...");
        let drain_start = Instant::now();
        loop {
            if drain_start.elapsed() > Duration::from_secs(120) {
                tracing::warn!("Pool drain timeout (120s)");
                break;
            }
            if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                if pending < 500 {
                    tracing::info!(pending, queued, "Pool drained");
                    break;
                }
                tracing::info!(pending, queued, "Draining...");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        let final_block = get_block_number(&client, &rpc_urls[0]).await?;
        analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;

        return Ok(());
    }

    // === Pre-sign mode (in-memory): sign all txs upfront, then send at high rate ===
    if cli.presign > 0 {
        tracing::info!("=== N42 Pre-sign Mode (legacy, use --burst for v10) ===");

        let presigned = presign_all(
            &accounts,
            &targets,
            cli.presign,
            rpc_urls.len(),
            cli.erc20_ratio,
        );

        let start_block = get_block_number(&client, &rpc_urls[0]).await?;
        if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
            tracing::info!(
                block = start_block,
                gas_limit = info.gas_limit,
                gas_limit_M = info.gas_limit / 1_000_000,
                "Chain active"
            );
        }

        let stats = Arc::new(Stats::new());
        stats.start_block.store(start_block, Ordering::Relaxed);
        let start = Instant::now();

        let reporter = spawn_reporter(
            stats.clone(),
            client.clone(),
            rpc_urls[0].clone(),
            start,
            start_block,
        );

        stop.store(false, Ordering::Relaxed);
        run_presign_send(
            presigned,
            &rpc_urls,
            &client,
            &stats,
            &semaphore,
            cli.batch_size,
            cli.target_tps,
            cli.max_pool,
            cli.resume_pool,
            &stop,
        )
        .await;

        reporter.abort();

        let sent = stats.sent.load(Ordering::Relaxed);
        let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
        let http_err = stats.http_errors.load(Ordering::Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        let end_block = get_block_number(&client, &rpc_urls[0]).await?;
        let blocks = end_block - start_block;

        tracing::info!("=== PRE-SIGN RESULT ===");
        tracing::info!(
            presign_total = cli.presign,
            effective_tps = format!("{:.1}", sent as f64 / elapsed.max(1.0)),
            injection_tps = format!("{:.1}", cli.presign as f64 / elapsed.max(1.0)),
            sent,
            rpc_err,
            http_err,
            blocks,
            avg_tx_per_block = sent / blocks.max(1),
            duration = format!("{:.1}s", elapsed),
            avg_rpc_latency_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
            bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed),
            bp_total_ms = stats.backpressure_ms.load(Ordering::Relaxed),
            "Complete"
        );

        // Wait for pool to drain and blocks to be produced
        tracing::info!("Waiting for pending pool to drain...");
        let drain_start = Instant::now();
        loop {
            if drain_start.elapsed() > Duration::from_secs(120) {
                tracing::warn!("Pool drain timeout (120s)");
                break;
            }
            if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                if pending < 500 {
                    tracing::info!(pending, queued, "Pool drained");
                    break;
                }
                tracing::info!(pending, queued, "Draining...");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        let final_block = get_block_number(&client, &rpc_urls[0]).await?;
        analyze_blocks(&client, &rpc_urls[0], start_block, final_block).await;

        return Ok(());
    }

    // Pre-fill tx pool if requested
    if cli.prefill > 0 {
        let prefill_start = Instant::now();
        let prefill_total = cli.prefill as usize;
        let batch_sz = cli.batch_size;
        let apb = cli.accounts_per_batch.min(accounts.len()).max(1);
        let num_groups = accounts.len().div_ceil(apb);
        let mut group_idx = 0usize;
        let mut sent = 0usize;
        tracing::info!(txs = prefill_total, "Pre-filling tx pool...");

        while sent < prefill_total {
            let group_start = (group_idx % num_groups) * apb;
            let group_end = (group_start + apb).min(accounts.len());
            let group = &accounts[group_start..group_end];
            let rpc_url = rpc_urls[group[0].rpc_idx].clone();

            let this_batch = batch_sz.min(prefill_total - sent);
            let (raw_txs, _, _) =
                sign_mixed_batch(group, &targets, this_batch, group.len(), cli.erc20_ratio);
            let c = client.clone();
            let sem = semaphore.clone();
            let permit = sem.acquire_owned().await.unwrap();
            tokio::spawn(async move {
                let _ = send_batch(&c, &rpc_url, &raw_txs).await;
                drop(permit);
            });

            sent += this_batch;
            group_idx += 1;
        }

        // Wait for all in-flight prefill requests
        tokio::time::sleep(Duration::from_secs(2)).await;
        sync_nonces_parallel(&accounts, &rpc_urls, &client).await?;

        if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
            tracing::info!(
                prefill = prefill_total,
                elapsed_ms = prefill_start.elapsed().as_millis(),
                pool_pending = pending,
                pool_queued = queued,
                "Pre-fill complete (nonces resynced)"
            );
        }
    }

    let start_block = get_block_number(&client, &rpc_urls[0]).await?;

    if let Ok(info) = get_block_info(&client, &rpc_urls[0], start_block).await {
        tracing::info!(
            block = start_block,
            gas_limit = info.gas_limit,
            gas_limit_M = info.gas_limit / 1_000_000,
            max_eth_transfers = info.gas_limit / TRANSFER_GAS,
            "Chain active"
        );
    }

    if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
        tracing::info!(pending, queued, "Initial txpool status");
    }

    let stats = Arc::new(Stats::new());
    stats.start_block.store(start_block, Ordering::Relaxed);

    if cli.step {
        // Extended TPS levels to push 2G gas limit (~95K TPS theoretical max)
        let tps_levels = [3000, 7500, 15000, 25000, 40000, 60000, 80000, 100000];
        let step_duration = Duration::from_secs(cli.duration);

        for &target_tps in &tps_levels {
            sync_nonces_parallel(&accounts, &rpc_urls, &client).await?;

            stats.reset();
            let sb = get_block_number(&client, &rpc_urls[0]).await?;
            stats.start_block.store(sb, Ordering::Relaxed);
            let start = Instant::now();

            // Scale accounts_per_batch with TPS level to minimize nonce gaps
            let apb = if target_tps >= 40000 {
                2000 // 2000 accounts/batch
            } else if target_tps >= 15000 {
                1000 // 1000 accounts/batch
            } else if target_tps >= 7500 {
                500 // 500 accounts/batch
            } else {
                cli.accounts_per_batch
            };

            // v10: use smaller batches (500) for faster HTTP round trips
            // Smaller payload = faster serialize/deserialize = lower latency
            let bs = cli.batch_size; // default 500 in v10

            tracing::info!("========================================");
            tracing::info!(
                target_tps,
                accounts_per_batch = apb,
                batch_size = bs,
                num_accounts = accounts.len(),
                "STEP TEST starting"
            );

            let reporter = spawn_reporter(
                stats.clone(),
                client.clone(),
                rpc_urls[0].clone(),
                start,
                sb,
            );

            stop.store(false, Ordering::Relaxed);
            run_test(
                &accounts,
                &targets,
                &rpc_urls,
                &client,
                &stats,
                &semaphore,
                target_tps,
                bs,
                apb,
                cli.erc20_ratio,
                step_duration,
                cli.max_pool,
                cli.resume_pool,
                &stop,
            )
            .await;

            reporter.abort();

            let sent = stats.sent.load(Ordering::Relaxed);
            let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
            let http_err = stats.http_errors.load(Ordering::Relaxed);
            let failed = rpc_err + http_err;
            let elapsed = start.elapsed().as_secs_f64();
            let end_block = get_block_number(&client, &rpc_urls[0]).await?;
            let blocks = end_block - sb;
            let effective_tps = sent as f64 / elapsed.max(1.0);
            let fail_rate = if sent + failed > 0 {
                (failed as f64 / (sent + failed) as f64) * 100.0
            } else {
                0.0
            };

            tracing::info!(
                target_tps,
                effective_tps = format!("{:.1}", effective_tps),
                sent,
                rpc_err,
                http_err,
                blocks,
                avg_tx_per_block = sent / blocks.max(1),
                fail_rate = format!("{:.1}%", fail_rate),
                avg_rpc_latency_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
                avg_sign_us = format!("{:.1}", stats.avg_sign_us()),
                bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed),
                bp_total_ms = stats.backpressure_ms.load(Ordering::Relaxed),
                nonce_resyncs = stats.nonce_resyncs.load(Ordering::Relaxed),
                "RESULT"
            );

            analyze_blocks(&client, &rpc_urls[0], sb, end_block).await;

            if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                tracing::info!(pending, queued, "txpool after step");
            }

            if blocks == 0 && target_tps > 500 {
                tracing::warn!(
                    target = target_tps,
                    "STALL DETECTED - no new blocks produced, stopping"
                );
                break;
            }

            if effective_tps < target_tps as f64 * 0.3 && target_tps > 500 {
                tracing::info!(
                    effective = format!("{:.0}", effective_tps),
                    target = target_tps,
                    "CEILING DETECTED - stopping"
                );
                break;
            }

            // Drain pending pool between steps
            tracing::info!("Waiting for pending pool to drain...");
            let drain_start = Instant::now();
            loop {
                if drain_start.elapsed() > Duration::from_secs(30) {
                    tracing::warn!("Pool drain timeout (30s), continuing anyway");
                    break;
                }
                if let Ok((pending, queued)) = get_txpool_status(&client, &rpc_urls[0]).await {
                    if pending < 500 {
                        tracing::info!(
                            pending,
                            queued,
                            elapsed_ms = drain_start.elapsed().as_millis(),
                            "Pending pool drained"
                        );
                        break;
                    }
                    tracing::info!(pending, queued, "Draining pending pool...");
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    } else {
        let start = Instant::now();
        let reporter = spawn_reporter(
            stats.clone(),
            client.clone(),
            rpc_urls[0].clone(),
            start,
            start_block,
        );

        stop.store(false, Ordering::Relaxed);
        run_test(
            &accounts,
            &targets,
            &rpc_urls,
            &client,
            &stats,
            &semaphore,
            cli.target_tps,
            cli.batch_size,
            cli.accounts_per_batch,
            cli.erc20_ratio,
            Duration::from_secs(cli.duration),
            cli.max_pool,
            cli.resume_pool,
            &stop,
        )
        .await;

        reporter.abort();

        let sent = stats.sent.load(Ordering::Relaxed);
        let rpc_err = stats.rpc_errors.load(Ordering::Relaxed);
        let http_err = stats.http_errors.load(Ordering::Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        let end_block = get_block_number(&client, &rpc_urls[0]).await?;
        let blocks = end_block - start_block;

        tracing::info!("=== FINAL RESULT ===");
        tracing::info!(
            target_tps = cli.target_tps,
            effective_tps = format!("{:.1}", sent as f64 / elapsed.max(1.0)),
            sent,
            rpc_err,
            http_err,
            blocks,
            avg_tx_per_block = sent / blocks.max(1),
            duration = format!("{:.0}s", elapsed),
            avg_rpc_latency_ms = format!("{:.1}", stats.avg_rpc_latency_ms()),
            avg_sign_us = format!("{:.1}", stats.avg_sign_us()),
            bp_pauses = stats.backpressure_pauses.load(Ordering::Relaxed),
            bp_total_ms = stats.backpressure_ms.load(Ordering::Relaxed),
            nonce_resyncs = stats.nonce_resyncs.load(Ordering::Relaxed),
            "Complete"
        );

        analyze_blocks(&client, &rpc_urls[0], start_block, end_block).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Transaction, TxEnvelope, transaction::SignerRecoverable};
    use alloy_eips::eip2718::Decodable2718;

    fn targets(count: usize) -> Vec<Address> {
        (0..count)
            .map(|i| {
                Address::from_slice(
                    &alloy_primitives::keccak256(format!("n42-recipient-{i}")).as_slice()[12..],
                )
            })
            .collect()
    }

    fn configured(count: usize, rpcs: usize, targets: &[Address]) -> Vec<Arc<TestAccount>> {
        let mut accounts = create_accounts(count, rpcs);
        configure_recipients(&mut accounts, targets).unwrap();
        accounts
    }

    fn check_tx(
        raw: &[u8],
        accounts: &[Arc<TestAccount>],
        targets: &[Address],
        counts: &mut [u64],
    ) -> Address {
        let mut bytes = raw;
        let tx = TxEnvelope::decode_2718(&mut bytes).unwrap();
        assert!(bytes.is_empty());
        let sender = tx.recover_signer().unwrap();
        let i = accounts.iter().position(|a| a.address == sender).unwrap();
        assert_eq!(tx.chain_id(), Some(chain_id()));
        assert_eq!(tx.nonce(), counts[i]);
        assert_eq!(
            tx.to(),
            Some(
                targets[((tx.nonce() as u128 * accounts.len() as u128 + i as u128)
                    % targets.len() as u128) as usize]
            )
        );
        assert_eq!(tx.gas_limit(), TRANSFER_GAS);
        assert_eq!(tx.value(), U256::from(TRANSFER_VALUE));
        counts[i] += 1;
        sender
    }

    #[test]
    fn passive_mapping_covers_full_recipient_set_across_windows() {
        let targets = targets(147_000);
        let accounts = configured(5000, 4, &targets);
        for start in [0, 44, 88] {
            let mut counts = vec![0; targets.len()];
            for nonce in start..start + 44 {
                for a in &accounts {
                    counts[recipient_index(a, nonce, targets.len())] += 1;
                }
            }
            assert!(counts.iter().all(|&c| c == 1 || c == 2));
            assert_eq!(counts.iter().sum::<usize>(), 220_000);
        }
        let a = &accounts[4999];
        assert_eq!(
            recipient_index(a, u64::MAX, targets.len()),
            ((u128::from(u64::MAX) * 5000 + 4999) % 147_000) as usize
        );
        let legacy = create_accounts(2, 1);
        assert_eq!(recipient_index(&legacy[1], 123, 17), 123 % 17);
    }

    #[test]
    fn rejects_empty_duplicate_and_sender_recipients() {
        assert!(configure_recipients(&mut create_accounts(2, 1), &[]).is_err());
        let t = targets(1);
        assert!(configure_recipients(&mut create_accounts(2, 1), &[t[0], t[0]]).is_err());
        let mut accounts = create_accounts(2, 1);
        let sender = accounts[0].address;
        assert!(configure_recipients(&mut accounts, &[sender]).is_err());
        let a = &accounts[0];
        a.nonce.store(u64::MAX - 1, Ordering::Relaxed);
        assert!(reserve_nonces(a, 2).is_err());
        assert_eq!(a.nonce.load(Ordering::Relaxed), u64::MAX - 1);
    }

    #[test]
    fn signed_online_memory_and_file_paths_match() {
        let t = targets(37);
        let accounts = configured(8, 4, &t);
        let mut online = Vec::new();
        // RPC-local, noncontiguous subsets must retain the GLOBAL sender index.
        for rpc in 0..4 {
            let subset: Vec<_> = accounts
                .iter()
                .filter(|a| a.rpc_idx == rpc)
                .cloned()
                .collect();
            online.push(sign_mixed_batch(&subset, &t, 10, 2, 0).0);
        }
        let memory = presign_all(&configured(8, 4, &t), &t, 40, 4, 0);
        assert_eq!(online, memory);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("txs.bin");
        let path = path.to_str().unwrap();
        presign_and_save(&configured(8, 4, &t), &t, 40, 4, 0, path).unwrap();
        assert_eq!(load_presigned(path).unwrap(), memory);
        for endpoints in [1, 4, 7] {
            let loaded = load_presigned_binary(path, endpoints).unwrap();
            let mut counts = vec![0; 8];
            for (raw, recorded) in loaded.iter().flatten() {
                assert_eq!(
                    check_tx(raw, &accounts, &t, &mut counts).as_slice(),
                    recorded
                );
            }
            assert_eq!(counts, vec![5; 8]);
        }
    }

    #[test]
    fn bounded_file_jobs_preserve_nonce_order_and_exact_replacement() {
        let t = targets(7);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("txs.bin");
        let path = path.to_str().unwrap();
        let total = 3 * 1024 + 7;
        let accounts = configured(3, 2, &t);
        presign_and_save(&accounts, &t, total, 2, 0, path).unwrap();
        assert_eq!(
            load_presigned(path).unwrap(),
            presign_all(&configured(3, 2, &t), &t, total, 2, 0)
        );
        let original = std::fs::read(path).unwrap();
        assert!(presign_and_save(&accounts, &t, 1, 0, 0, path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), original);
        presign_and_save(&configured(3, 2, &t), &t, 4, 2, 0, path).unwrap();
        assert!(std::fs::metadata(path).unwrap().len() < original.len() as u64);
        assert_eq!(
            load_presigned_binary(path, 2)
                .unwrap()
                .iter()
                .map(Vec::len)
                .sum::<usize>(),
            4
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn long_workload_exposes_all_senders_in_each_nonce_round() {
        let t = targets(37);
        let accounts = configured(8, 4, &t);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("txs.bin");
        let path = path.to_str().unwrap();
        presign_and_save(&accounts, &t, 8 * 1025, 4, 0, path).unwrap();
        let groups = load_presigned_binary(path, 4).unwrap();
        for (rpc, group) in groups.iter().enumerate() {
            for (position, (raw, recorded)) in group.iter().enumerate() {
                let tx = TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap();
                let sender = accounts[rpc + (position % 2) * 4].address;
                assert_eq!(recorded, sender.as_slice());
                assert_eq!(tx.nonce(), (position / 2) as u64);
            }
        }
        assert_eq!(
            interleave_senders(vec![vec![1, 2, 3], vec![], vec![4]]),
            vec![1, 4, 2, 3]
        );
    }

    #[test]
    fn loaders_reject_tails_truncation_and_forged_counts() {
        let t = targets(3);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("txs.bin");
        let path = path.to_str().unwrap();
        presign_and_save(&configured(2, 2, &t), &t, 8, 2, 0, path).unwrap();
        let original = std::fs::read(path).unwrap();
        let mut cases = Vec::new();
        let mut tail = original.clone();
        tail.push(0);
        cases.push(tail);
        cases.push(original[..original.len() - 1].to_vec());
        let mut count = original.clone();
        count[17..25].copy_from_slice(&7u64.to_le_bytes());
        cases.push(count);
        let mut group = original.clone();
        group[25..33].copy_from_slice(&u64::MAX.to_le_bytes());
        cases.push(group);
        let mut chain = original.clone();
        chain[5..13].copy_from_slice(&(chain_id() + 1).to_le_bytes());
        cases.push(chain);
        for bytes in cases {
            std::fs::write(path, bytes).unwrap();
            assert!(load_presigned(path).is_err());
            assert!(load_presigned_binary(path, 2).is_err());
        }
    }

    #[test]
    fn offline_genesis_checks_chain_nonce_and_funding() {
        let t = targets(2);
        let a = configured(2, 2, &t);
        let mut alloc = serde_json::Map::new();
        for addr in a.iter().map(|a| a.address).chain(t.iter().copied()) {
            alloc.insert(
                format!("{addr}"),
                serde_json::json!({"balance": "0x100000000000000000000"}),
            );
        }
        let mut genesis = serde_json::json!({"config": {"chainId": chain_id()}, "alloc": alloc});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("genesis.json");
        let path = path.to_str().unwrap();
        let check = |g: &serde_json::Value| {
            std::fs::write(path, serde_json::to_vec(g).unwrap()).unwrap();
            validate_presign_genesis(path, &a, &t, 12, 0)
        };
        check(&genesis).unwrap();
        genesis["config"]["chainId"] = (chain_id() + 1).into();
        assert!(check(&genesis).is_err());
        genesis["config"]["chainId"] = chain_id().into();
        let key = format!("{}", a[0].address);
        genesis["alloc"][&key]["nonce"] = "0x1".into();
        assert!(check(&genesis).is_err());
        genesis["alloc"][&key]["nonce"] = "0x0".into();
        genesis["alloc"][&key]["balance"] = "0x1".into();
        assert!(check(&genesis).is_err());
        genesis["alloc"]
            .as_object_mut()
            .unwrap()
            .remove(&t[0].to_string());
        assert!(check(&genesis).is_err());
    }

    #[test]
    fn malformed_nonce_responses_fail_closed() {
        for response in [
            serde_json::json!({}),
            serde_json::json!({"error": {"code": -1}}),
            serde_json::json!({"result": "0xno"}),
            serde_json::json!({"result": "0x10000000000000000"}),
        ] {
            assert!(parse_nonce_response(&response).is_err());
        }
        assert_eq!(
            parse_nonce_response(&serde_json::json!({"result":"0x2a"})).unwrap(),
            42
        );
    }

    #[test]
    #[ignore = "requires explicitly generated fresh four-node workload files"]
    fn audit_generated_fresh_four_workload() {
        audit_workload(220_000);
    }

    #[test]
    #[ignore = "requires explicitly generated 72M four-node workload file"]
    fn audit_generated_fresh_four_minute() {
        audit_workload(72_000_000);
    }

    fn audit_workload(expected_total: usize) {
        let runtime = std::env::var("N42_TEST_FRESH_RUNTIME").expect("N42_TEST_FRESH_RUNTIME");
        let path = std::env::var("N42_TEST_PRESIGNED_FILE").expect("N42_TEST_PRESIGNED_FILE");
        let t: Vec<Address> = serde_json::from_slice(
            &std::fs::read(Path::new(&runtime).join("recipients.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(t.len(), 147_000);
        let accounts = configured(5000, 4, &t);
        let by_sender: std::collections::HashMap<_, _> = accounts
            .iter()
            .enumerate()
            .map(|(i, a)| (a.address, i))
            .collect();
        let by_target: std::collections::HashMap<_, _> =
            t.iter().enumerate().map(|(i, a)| (*a, i)).collect();
        let file = load_presigned_binary(&path, 4).unwrap();
        let total: usize = file.iter().map(Vec::len).sum();
        assert_eq!(total, expected_total);
        validate_presign_genesis(
            Path::new(&runtime)
                .join("artifacts/genesis.json")
                .to_str()
                .unwrap(),
            &accounts,
            &t,
            total as u64,
            0,
        )
        .unwrap();
        let mut counts = vec![0u64; 5000];
        let mut coverage = vec![0usize; t.len()];
        for (rpc, group) in file.iter().enumerate() {
            assert_eq!(group.len(), expected_total / 4);
            for (raw, recorded) in group.iter().take(55_000) {
                let mut bytes = raw.as_slice();
                let tx = TxEnvelope::decode_2718(&mut bytes).unwrap();
                assert!(bytes.is_empty());
                let sender = tx.recover_signer().unwrap();
                assert_eq!(sender.as_slice(), recorded);
                let i = by_sender[&sender];
                assert_eq!(i % 4, rpc);
                assert_eq!(tx.nonce(), counts[i]);
                assert_eq!(tx.chain_id(), Some(941004));
                assert_eq!(tx.gas_limit(), TRANSFER_GAS);
                assert_eq!(tx.value(), U256::from(TRANSFER_VALUE));
                let target = tx.to().unwrap();
                let index = ((counts[i] * 5000 + i as u64) % 147_000) as usize;
                assert_eq!(target, t[index]);
                assert_eq!(by_target[&target], index);
                coverage[index] += 1;
                counts[i] += 1;
            }
        }
        assert_eq!(counts, vec![44; 5000]);
        assert!(coverage.iter().all(|&c| c == 1 || c == 2));
        println!(
            "loaded complete framing of {expected_total} records; verified first 55000 per RPC: 220000 secp256k1 signatures, chain 941004, 5000 senders, all 147000 recipients, contiguous nonces 0..43; no chain execution measured"
        );
    }

    #[tokio::test]
    async fn nonce_sync_errors_do_not_silently_sign_from_zero() {
        let accounts = create_accounts(1, 1);
        accounts[0].nonce.store(9, Ordering::Relaxed);
        assert!(
            sync_nonces_parallel(
                &accounts,
                &["not-a-url".to_owned()],
                &reqwest::Client::new()
            )
            .await
            .is_err()
        );
        assert_eq!(accounts[0].nonce.load(Ordering::Relaxed), 9);
    }
}
