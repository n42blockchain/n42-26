//! Geth-style transaction traces answered from a once-per-block trace.
//!
//! reth traces transaction `i` of a block by replaying transactions `0..i` on
//! the parent state first, so an explorer that traces every transaction of a
//! block (Blockscout's geth variant: batches of `debug_traceTransaction` with
//! `callTracer`) costs O(n^2) executions per block. Here a request for a
//! transaction of a block with at least [`TraceCacheConfig::min_block_txs`]
//! transactions, under a deterministic built-in tracer, traces the whole block
//! once (reth's own `debug_traceBlockByHash`: the same replay, the same tracing
//! permit), keeps every transaction's result keyed by (block hash, options) and
//! answers from it; concurrent requests for one block wait for that one trace.
//! Each result is the one the per-transaction path computes (same parent
//! state, same preceding transactions, same tracer and transaction context).
//!
//! `debug_traceBlockByHash` and `debug_traceBlockByNumber` (by number, not by
//! tag) use and fill the same entries, so a block traced whole and then per
//! transaction (or twice whole) is replayed once.
//!
//! Anything else -- JS and struct-logger tracers, small blocks, unknown
//! transactions or blocks, a block whose trace fails -- goes to reth's own
//! handler unchanged. `N42_TRACE_BLOCK_CACHE_TXS` bounds the cached results
//! (transactions; least recently used blocks are evicted first; 0 turns the
//! cache off), `N42_TRACE_BLOCK_CACHE_MIN_TXS` sets the block size from which
//! the block path is taken.
//!
//! Ported from n42-rs (`bin/n42/src/trace_cache.rs`, docs/EXPLORER_RPC_PERF.md).

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use alloy_rpc_types_trace::geth::{
    GethDebugBuiltInTracerType, GethDebugTracerType, GethDebugTracingOptions, GethTrace,
    TraceResult,
};
use futures::future::BoxFuture;
use jsonrpsee::types::ErrorObjectOwned;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::OnceCell;

/// Where a transaction sits: its block's hash, its index there, and the
/// block's transaction count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxLocation {
    /// The including block.
    pub block_hash: B256,
    /// The transaction's index in it.
    pub index: usize,
    /// The block's transaction count.
    pub block_txs: usize,
}

/// A block to trace: by hash, or by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockRef {
    /// A block hash.
    Hash(B256),
    /// A block number.
    Number(u64),
}

/// Finds a transaction (None: unknown, the fallback answers).
pub type LocateTxFn = Arc<dyn Fn(B256) -> BoxFuture<'static, Option<TxLocation>> + Send + Sync>;
/// Finds a block: its hash and transaction count (None: unknown, the fallback answers).
pub type LocateBlockFn =
    Arc<dyn Fn(BlockRef) -> BoxFuture<'static, Option<(B256, usize)>> + Send + Sync>;
/// reth's `debug_traceBlockByHash`.
pub type TraceBlockFn = Arc<
    dyn Fn(
            B256,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<Vec<TraceResult>, ErrorObjectOwned>>
        + Send
        + Sync,
>;
/// reth's `debug_traceBlockByNumber`.
pub type TraceBlockByNumberFn = Arc<
    dyn Fn(
            BlockNumberOrTag,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<Vec<TraceResult>, ErrorObjectOwned>>
        + Send
        + Sync,
>;
/// reth's `debug_traceTransaction`.
pub type TraceTxFn = Arc<
    dyn Fn(
            B256,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<GethTrace, ErrorObjectOwned>>
        + Send
        + Sync,
>;

/// The operations the cache is built on: reth's handlers and two lookups.
#[derive(Clone)]
pub struct TraceBackend {
    /// Transaction lookup.
    pub locate_tx: LocateTxFn,
    /// Block lookup.
    pub locate_block: LocateBlockFn,
    /// reth's `debug_traceBlockByHash`.
    pub trace_block: TraceBlockFn,
    /// reth's `debug_traceBlockByNumber`.
    pub trace_block_by_number: TraceBlockByNumberFn,
    /// reth's `debug_traceTransaction`.
    pub trace_tx: TraceTxFn,
}

/// Sizing of the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceCacheConfig {
    /// Cached transaction results at most (0: off).
    pub max_txs: usize,
    /// Blocks with fewer transactions take reth's path.
    pub min_block_txs: usize,
}

impl Default for TraceCacheConfig {
    fn default() -> Self {
        Self {
            max_txs: 200_000,
            min_block_txs: 4,
        }
    }
}

impl TraceCacheConfig {
    /// The defaults with `N42_TRACE_BLOCK_CACHE_TXS` / `N42_TRACE_BLOCK_CACHE_MIN_TXS` applied.
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Some(v) = env_usize("N42_TRACE_BLOCK_CACHE_TXS") {
            config.max_txs = v;
        }
        if let Some(v) = env_usize("N42_TRACE_BLOCK_CACHE_MIN_TXS") {
            config.min_block_txs = v;
        }
        config
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

/// A block's traces: computed once; `Err` when the block trace failed (its
/// requests then take reth's path).
type Entry = Arc<OnceCell<Result<Arc<Vec<TraceResult>>, ()>>>;
type Key = (B256, String);

#[derive(Default)]
struct Lru {
    map: HashMap<Key, (Entry, usize)>,
    order: VecDeque<Key>,
    txs: usize,
}

/// Counters, for measurements and tests.
#[derive(Debug, Default)]
pub struct TraceCacheStats {
    /// Requests answered from a cached block trace.
    pub hits: AtomicU64,
    /// Block traces run to fill the cache.
    pub block_traces: AtomicU64,
    /// Requests sent to reth's own handler.
    pub fallbacks: AtomicU64,
}

/// The cache and the operations it is built on.
pub struct BlockTraceCache {
    config: TraceCacheConfig,
    backend: TraceBackend,
    lru: Mutex<Lru>,
    /// Counters.
    pub stats: TraceCacheStats,
}

impl std::fmt::Debug for BlockTraceCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockTraceCache")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The options key of a cacheable request: the options minus `timeout` (it
/// bounds a JS tracer's run and changes no built-in tracer's output), or None
/// when the tracer's per-transaction answer could differ from its in-block one
/// (JS tracers, the struct logger) or is too large to keep.
pub fn cache_key(opts: &GethDebugTracingOptions) -> Option<String> {
    match opts.tracer.as_ref()? {
        GethDebugTracerType::BuiltInTracer(
            GethDebugBuiltInTracerType::CallTracer
            | GethDebugBuiltInTracerType::FlatCallTracer
            | GethDebugBuiltInTracerType::PreStateTracer,
        ) => {}
        _ => return None,
    }
    let mut keyed = opts.clone();
    keyed.timeout = None;
    serde_json::to_string(&keyed).ok()
}

impl BlockTraceCache {
    /// A cache over the given operations.
    pub fn new(config: TraceCacheConfig, backend: TraceBackend) -> Self {
        Self {
            config,
            backend,
            lru: Mutex::new(Lru::default()),
            stats: TraceCacheStats::default(),
        }
    }

    /// The configuration.
    pub const fn config(&self) -> TraceCacheConfig {
        self.config
    }

    fn cacheable_key(&self, opts: Option<&GethDebugTracingOptions>) -> Option<String> {
        if self.config.max_txs == 0 {
            return None;
        }
        cache_key(opts?)
    }

    fn cacheable_size(&self, txs: usize) -> bool {
        txs >= self.config.min_block_txs && txs <= self.config.max_txs
    }

    /// The entry for a key, created (and older blocks evicted) on a miss.
    fn entry(&self, key: Key, txs: usize) -> Entry {
        let mut lru = self
            .lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((entry, _)) = lru.map.get(&key) {
            let entry = entry.clone();
            if let Some(pos) = lru.order.iter().position(|k| *k == key) {
                let k = lru.order.remove(pos).expect("position is in range");
                lru.order.push_back(k);
            }
            return entry;
        }
        while lru.txs + txs > self.config.max_txs {
            let Some(old) = lru.order.pop_front() else {
                break;
            };
            if let Some((_, n)) = lru.map.remove(&old) {
                lru.txs -= n;
            }
        }
        let entry: Entry = Arc::new(OnceCell::new());
        lru.map.insert(key.clone(), (entry.clone(), txs));
        lru.order.push_back(key);
        lru.txs += txs;
        entry
    }

    /// The traces of a block under cacheable options, computed once.
    async fn block_traces(
        &self,
        block_hash: B256,
        block_txs: usize,
        key: String,
        opts: &GethDebugTracingOptions,
    ) -> Result<Arc<Vec<TraceResult>>, ()> {
        let entry = self.entry((block_hash, key), block_txs);
        entry
            .get_or_init(|| async {
                self.stats.block_traces.fetch_add(1, Ordering::Relaxed);
                let mut block_opts = opts.clone();
                block_opts.timeout = None;
                (self.backend.trace_block)(block_hash, Some(block_opts))
                    .await
                    .map(Arc::new)
                    .map_err(|_| ())
            })
            .await
            .clone()
    }

    fn fallback_tx(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> BoxFuture<'static, Result<GethTrace, ErrorObjectOwned>> {
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        (self.backend.trace_tx)(hash, opts)
    }

    /// `debug_traceTransaction`.
    pub async fn trace_transaction(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<GethTrace, ErrorObjectOwned> {
        let Some(key) = self.cacheable_key(opts.as_ref()) else {
            return self.fallback_tx(hash, opts).await;
        };
        let Some(loc) = (self.backend.locate_tx)(hash).await else {
            return self.fallback_tx(hash, opts).await;
        };
        if !self.cacheable_size(loc.block_txs) {
            return self.fallback_tx(hash, opts).await;
        }
        let traces = self
            .block_traces(
                loc.block_hash,
                loc.block_txs,
                key,
                opts.as_ref().expect("a key implies options"),
            )
            .await;
        if let Ok(traces) = traces
            && let Some(TraceResult::Success { result, tx_hash }) = traces.get(loc.index)
            && tx_hash.is_none_or(|h| h == hash)
        {
            self.stats.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(result.clone());
        }
        self.fallback_tx(hash, opts).await
    }

    /// The cached traces of a whole block, or None when reth's handler should answer.
    async fn cached_block(
        &self,
        block: BlockRef,
        opts: Option<&GethDebugTracingOptions>,
    ) -> Option<Vec<TraceResult>> {
        let key = self.cacheable_key(opts)?;
        let (block_hash, txs) = (self.backend.locate_block)(block).await?;
        if !self.cacheable_size(txs) {
            return None;
        }
        let traces = self
            .block_traces(block_hash, txs, key, opts.expect("a key implies options"))
            .await
            .ok()?;
        self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Some(traces.as_ref().clone())
    }

    /// `debug_traceBlockByHash`.
    pub async fn trace_block_by_hash(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Vec<TraceResult>, ErrorObjectOwned> {
        if let Some(traces) = self.cached_block(BlockRef::Hash(hash), opts.as_ref()).await {
            return Ok(traces);
        }
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        (self.backend.trace_block)(hash, opts).await
    }

    /// `debug_traceBlockByNumber`: numbered blocks from the cache, tags as reth answers them.
    pub async fn trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Vec<TraceResult>, ErrorObjectOwned> {
        if let BlockNumberOrTag::Number(number) = block
            && let Some(traces) = self
                .cached_block(BlockRef::Number(number), opts.as_ref())
                .await
        {
            return Ok(traces);
        }
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        (self.backend.trace_block_by_number)(block, opts).await
    }

    /// The JSON-RPC module that replaces reth's `debug_traceTransaction`,
    /// `debug_traceBlockByHash` and `debug_traceBlockByNumber`.
    pub fn into_rpc(self: Arc<Self>) -> jsonrpsee::RpcModule<Arc<Self>> {
        let mut module = jsonrpsee::RpcModule::new(self);
        module
            .register_async_method("debug_traceTransaction", |params, cache, _| async move {
                let mut seq = params.sequence();
                let hash: B256 = seq.next()?;
                let opts: Option<GethDebugTracingOptions> = seq.optional_next()?;
                cache.trace_transaction(hash, opts).await
            })
            .expect("fresh module");
        module
            .register_async_method("debug_traceBlockByHash", |params, cache, _| async move {
                let mut seq = params.sequence();
                let hash: B256 = seq.next()?;
                let opts: Option<GethDebugTracingOptions> = seq.optional_next()?;
                cache.trace_block_by_hash(hash, opts).await
            })
            .expect("fresh module");
        module
            .register_async_method("debug_traceBlockByNumber", |params, cache, _| async move {
                let mut seq = params.sequence();
                let block: BlockNumberOrTag = seq.next()?;
                let opts: Option<GethDebugTracingOptions> = seq.optional_next()?;
                cache.trace_block_by_number(block, opts).await
            })
            .expect("fresh module");
        module
    }
}

#[cfg(test)]
#[path = "trace_cache_tests.rs"]
mod tests;
