//! What the engine holds unpersisted, and a periodic memory line.
//!
//! Every canonical block the engine has not yet written to disk stays in
//! memory with its transactions, receipts, bundle state and hashed state. On
//! an execution owner under sustained load persistence keeps less than the
//! chain makes, so that backlog grows for as long as the load lasts.
//!
//! `N42_MEM_LOG_SECS=<s>` logs an `N42_MEM` line every `s` seconds (0: off):
//! resident memory, the allocator's counters when the binary registers them,
//! RocksDB's memtables, the unpersisted backlog, the frame queue, and the
//! sizes of the long-lived
//! structures (`structures=`: entry counts and bytes by name; `_mib` names
//! are MiB, the rest counts).

use std::sync::OnceLock;
use std::time::Duration;

/// Canonical blocks the engine holds in memory, not yet persisted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backlog {
    pub blocks: u64,
    pub transactions: u64,
}

type BacklogSource = Box<dyn Fn() -> Backlog + Send + Sync>;

/// Allocator counters, in bytes, by name.
type AllocatorSource = Box<dyn Fn() -> Vec<(&'static str, u64)> + Send + Sync>;

/// Memtable memory of reth's RocksDB tables, in bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RocksdbMemtables {
    /// Every memtable still allocated, flushed ones RocksDB keeps as history
    /// included (`rocksdb.size-all-mem-tables`).
    pub all: u64,
    /// The unflushed memtables only (`rocksdb.cur-size-all-mem-tables`).
    pub unflushed: u64,
}

type RocksdbSource = Box<dyn Fn() -> RocksdbMemtables + Send + Sync>;

/// Sizes of the structures this crate can see.
fn structures() -> Vec<(&'static str, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut sizes = vec![
        (
            "committed_blocks",
            n42_consensus_service::mem_stats::COMMITTED_BLOCKS.load(Relaxed),
        ),
        (
            "committed_block_mib",
            mib(n42_consensus_service::mem_stats::COMMITTED_BLOCK_BYTES.load(Relaxed)),
        ),
        (
            "served_blocks",
            n42_network::mem_stats::SERVED_GOV5_BLOCKS.load(Relaxed),
        ),
        (
            "served_block_mib",
            mib(n42_network::mem_stats::SERVED_GOV5_BLOCK_BYTES.load(Relaxed)),
        ),
    ];
    if let Some(store) = crate::payload::registered_qmdb_store()
        && let Some(stats) = store.memory_stats()
    {
        sizes.extend([
            ("qmdb_live_entries", stats.live_entries as u64),
            ("qmdb_blocks", stats.blocks as u64),
            ("qmdb_ops_mib", mib(stats.operations_bytes as u64)),
            ("qmdb_undo", stats.undo_records as u64),
            ("qmdb_undo_mib", mib(stats.undo_bytes as u64)),
            ("qmdb_read_views", stats.read_views as u64),
            ("qmdb_read_view_mib", mib(stats.read_view_bytes as u64)),
        ]);
    }
    sizes
}

fn backlog_source() -> &'static OnceLock<BacklogSource> {
    static SOURCE: OnceLock<BacklogSource> = OnceLock::new();
    &SOURCE
}

fn allocator_source() -> &'static OnceLock<AllocatorSource> {
    static SOURCE: OnceLock<AllocatorSource> = OnceLock::new();
    &SOURCE
}

fn rocksdb_source() -> &'static OnceLock<RocksdbSource> {
    static SOURCE: OnceLock<RocksdbSource> = OnceLock::new();
    &SOURCE
}

/// Registers how to read the engine's unpersisted backlog; the first
/// registration wins.
pub fn set_backlog_source(source: impl Fn() -> Backlog + Send + Sync + 'static) {
    let _ = backlog_source().set(Box::new(source));
}

/// Registers how to read the allocator's counters; the first registration
/// wins.
pub fn set_allocator_source(source: impl Fn() -> Vec<(&'static str, u64)> + Send + Sync + 'static) {
    let _ = allocator_source().set(Box::new(source));
}

/// Registers how to read RocksDB's memtables; the first registration wins.
pub fn set_rocksdb_source(source: impl Fn() -> RocksdbMemtables + Send + Sync + 'static) {
    let _ = rocksdb_source().set(Box::new(source));
}

/// The unpersisted backlog, when a source is registered.
pub fn backlog() -> Option<Backlog> {
    backlog_source().get().map(|source| source())
}

/// Resident set size of this process, from `/proc/self/statm`.
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

/// Starts the `N42_MEM` line when `N42_MEM_LOG_SECS` is set and above 0.
pub fn spawn_memory_log() {
    let seconds = std::env::var("N42_MEM_LOG_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if seconds == 0 {
        return;
    }
    let every = Duration::from_secs(seconds);
    let spawned = std::thread::Builder::new()
        .name("n42-mem".into())
        .spawn(move || {
            loop {
                log_memory();
                std::thread::sleep(every);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(target: "n42::mem", %error, "memory log thread not started");
    }
}

fn mib(bytes: u64) -> u64 {
    bytes >> 20
}

fn log_memory() {
    let rss = resident_bytes().unwrap_or(0);
    metrics::gauge!("n42_mem_resident_bytes").set(rss as f64);
    let allocator = allocator_source()
        .get()
        .map(|source| source())
        .unwrap_or_default();
    for (name, bytes) in &allocator {
        metrics::gauge!("n42_mem_allocator_bytes", "counter" => *name).set(*bytes as f64);
    }
    let allocator_mib = allocator
        .iter()
        .map(|(name, bytes)| format!("{name}={}", mib(*bytes)))
        .collect::<Vec<_>>()
        .join(" ");
    let memtables = rocksdb_source()
        .get()
        .map(|source| source())
        .unwrap_or_default();
    metrics::gauge!("n42_mem_rocksdb_memtable_bytes").set(memtables.all as f64);
    metrics::gauge!("n42_mem_rocksdb_memtable_unflushed_bytes").set(memtables.unflushed as f64);
    let backlog = backlog().unwrap_or_default();
    metrics::gauge!("n42_unpersisted_blocks").set(backlog.blocks as f64);
    metrics::gauge!("n42_unpersisted_transactions").set(backlog.transactions as f64);
    let frame_queue_pending = if crate::frame_queue::frame_queue_enabled() {
        crate::frame_queue::FrameQueue::global().pending()
    } else {
        0
    };
    let frame_store_frames = if n42_tx_types::frame_ref_blocks_enabled() {
        n42_tx_types::FrameStore::global().len()
    } else {
        0
    };
    let structures = structures();
    for (name, value) in &structures {
        metrics::gauge!("n42_mem_structure", "name" => *name).set(*value as f64);
    }
    let structures = structures
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    tracing::info!(
        target: "n42::mem",
        rss_mib = mib(rss),
        allocator_mib = %allocator_mib,
        rocksdb_memtable_mib = mib(memtables.all),
        rocksdb_memtable_unflushed_mib = mib(memtables.unflushed),
        unpersisted_blocks = backlog.blocks,
        unpersisted_txs = backlog.transactions,
        frame_queue_pending,
        frame_store_frames,
        structures = %structures,
        "N42_MEM"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_memory_is_read() {
        assert!(resident_bytes().is_some_and(|bytes| bytes > 0));
    }
}
