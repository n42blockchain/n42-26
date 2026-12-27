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
//! Results are kept as the JSON text reth's handler would have sent, so the
//! cache's size is the bytes it holds and a hit is a copy, not a
//! serialization. `N42_TRACE_BLOCK_CACHE_MB` bounds those bytes (default
//! [`DEFAULT_MAX_MB`]; least recently used blocks are evicted first; 0 turns
//! the cache off). A block whose results alone exceed the bound is answered
//! once and then remembered as uncacheable: its transactions take reth's
//! per-transaction path. `N42_TRACE_BLOCK_CACHE_MIN_TXS` sets the block size
//! from which the block path is taken.
//!
//! Anything else -- JS and struct-logger tracers, small blocks, unknown
//! transactions or blocks, a block whose trace fails -- goes to reth's own
//! handler unchanged.
//!
//! Ported from n42-rs (`bin/n42/src/trace_cache.rs`, docs/EXPLORER_RPC_PERF.md).

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::B256;
use alloy_rpc_types_trace::common::TraceResult;
use alloy_rpc_types_trace::geth::{
    GethDebugBuiltInTracerType, GethDebugTracerType, GethDebugTracingOptions,
};
use evm2_inspectors::tracing::DebugTrace;
use futures::future::BoxFuture;
use jsonrpsee::types::{ErrorCode, ErrorObjectOwned};
use lru::LruCache;
use reth_rpc::DebugApi;
use reth_rpc_api::DebugApiServer;
use reth_rpc_eth_api::{
    RpcTxReq,
    helpers::{EthTransactions, TraceExt},
};
use serde::Serialize;
use serde_json::value::RawValue;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::{OnceCell, Semaphore};

/// Default bound of the cached results, in MiB.
pub const DEFAULT_MAX_MB: usize = 512;

/// Entries (blocks under one tracer configuration) kept at most, whatever
/// their size: bounds the map when many blocks are small, failed or too large.
pub const MAX_ENTRIES: usize = 65_536;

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

/// One transaction's trace in a block's answer.
pub type BlockTrace = TraceResult<DebugTrace, String>;
/// Finds a transaction (None: unknown, the fallback answers).
pub type LocateTxFn = Arc<dyn Fn(B256) -> BoxFuture<'static, Option<TxLocation>> + Send + Sync>;
/// Finds a canonical block: its hash and transaction count (None: unknown,
/// the fallback answers).
pub type LocateBlockFn =
    Arc<dyn Fn(BlockRef) -> BoxFuture<'static, Option<(B256, usize)>> + Send + Sync>;
/// reth's `debug_traceBlockByHash`.
pub type TraceBlockFn = Arc<
    dyn Fn(
            B256,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<Vec<BlockTrace>, ErrorObjectOwned>>
        + Send
        + Sync,
>;
/// reth's `debug_traceBlockByNumber`.
pub type TraceBlockByNumberFn = Arc<
    dyn Fn(
            BlockNumberOrTag,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<Vec<BlockTrace>, ErrorObjectOwned>>
        + Send
        + Sync,
>;
/// reth's `debug_traceTransaction`.
pub type TraceTxFn = Arc<
    dyn Fn(
            B256,
            Option<GethDebugTracingOptions>,
        ) -> BoxFuture<'static, Result<DebugTrace, ErrorObjectOwned>>
        + Send
        + Sync,
>;

/// reth's block traces and transaction trace over `debug`.
///
/// Its served block methods stream their answer; [`DebugApi::debug_trace_block`]
/// is the same replay with the traces in hand. That one takes no tracing permit
/// of reth's, so at most `max_tracing_requests` run here at a time.
pub fn trace_fns<Eth>(
    debug: DebugApi<Eth>,
    max_tracing_requests: usize,
) -> (TraceBlockFn, TraceBlockByNumberFn, TraceTxFn)
where
    Eth: EthTransactions + TraceExt + 'static,
{
    let permits = Arc::new(Semaphore::new(max_tracing_requests.max(1)));
    let api = debug.clone();
    let trace = move |block: BlockId, opts: Option<GethDebugTracingOptions>| {
        let (api, permits) = (api.clone(), permits.clone());
        async move {
            let _permit = permits.acquire_owned().await;
            api.debug_trace_block(block, opts.unwrap_or_default())
                .await
                .map_err(Into::into)
        }
    };
    let by_hash = trace.clone();
    (
        Arc::new(move |hash, opts| Box::pin(by_hash(hash.into(), opts))),
        Arc::new(move |block, opts| Box::pin(trace(block.into(), opts))),
        Arc::new(move |hash, opts| {
            let api = debug.clone();
            Box::pin(async move {
                DebugApiServer::<RpcTxReq<Eth::NetworkTypes>>::debug_trace_transaction(
                    &api, hash, opts,
                )
                .await
            })
        }),
    )
}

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
    /// Bytes of cached results at most (0: off).
    pub max_bytes: usize,
    /// Blocks with fewer transactions take reth's path.
    pub min_block_txs: usize,
}

impl Default for TraceCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_MB * 1024 * 1024,
            min_block_txs: 4,
        }
    }
}

impl TraceCacheConfig {
    /// The defaults with `N42_TRACE_BLOCK_CACHE_MB` / `N42_TRACE_BLOCK_CACHE_MIN_TXS` applied.
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Some(mb) = env_usize("N42_TRACE_BLOCK_CACHE_MB") {
            config.max_bytes = mb.saturating_mul(1024 * 1024);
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

/// One transaction's answer, as JSON text.
#[derive(Debug)]
enum CachedItem {
    /// A traced transaction: the `result` and the hash the block trace reported.
    Success {
        tx_hash: Option<B256>,
        result: Box<RawValue>,
    },
    /// Anything else (a per-transaction error): the whole block item.
    Other(Box<RawValue>),
}

/// A block's results under one tracer configuration.
#[derive(Debug)]
struct BlockTraces {
    items: Vec<CachedItem>,
}

/// The item shape of reth's block answer (`TraceResult::Success`, same field
/// order and names) over an already serialized result.
#[derive(Serialize)]
struct SuccessItem<'a> {
    result: &'a RawValue,
    #[serde(skip_serializing_if = "Option::is_none", rename = "txHash")]
    tx_hash: Option<B256>,
}

impl BlockTraces {
    fn from_results(results: &[BlockTrace]) -> Result<Self, serde_json::Error> {
        let items = results
            .iter()
            .map(|item| match item {
                TraceResult::Success { result, tx_hash } => Ok(CachedItem::Success {
                    tx_hash: *tx_hash,
                    result: serde_json::value::to_raw_value(result)?,
                }),
                other => Ok(CachedItem::Other(serde_json::value::to_raw_value(other)?)),
            })
            .collect::<Result<_, serde_json::Error>>()?;
        Ok(Self { items })
    }

    /// Heap and inline bytes this block's results hold.
    fn bytes(&self) -> usize {
        self.items.len() * std::mem::size_of::<CachedItem>()
            + self
                .items
                .iter()
                .map(|item| match item {
                    CachedItem::Success { result, .. } => result.get().len(),
                    CachedItem::Other(raw) => raw.get().len(),
                })
                .sum::<usize>()
    }

    /// The block answer, byte for byte what reth's handler serializes.
    fn block_json(&self) -> Result<Box<RawValue>, serde_json::Error> {
        let mut out = String::with_capacity(self.bytes() + 2);
        out.push('[');
        for (i, item) in self.items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match item {
                CachedItem::Success { tx_hash, result } => {
                    out.push_str(&serde_json::to_string(&SuccessItem {
                        result,
                        tx_hash: *tx_hash,
                    })?)
                }
                CachedItem::Other(raw) => out.push_str(raw.get()),
            }
        }
        out.push(']');
        RawValue::from_string(out)
    }
}

/// A block's results: computed once; `Err` when the block trace failed or its
/// results exceed the bound (its requests then take reth's path).
type Entry = Arc<OnceCell<Result<Arc<BlockTraces>, ()>>>;
/// (canonical block hash, every tracing option but `timeout`), see [`cache_key`].
type Key = (B256, String);

struct Lru {
    map: LruCache<Key, (Entry, usize)>,
    bytes: usize,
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
    /// Bytes of results held now.
    pub bytes: AtomicU64,
    /// Blocks whose results alone exceeded the bound.
    pub oversized: AtomicU64,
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

/// The options key of a cacheable request: every field of the options
/// (`tracer`, `tracerConfig` and the default-tracer flags `enableMemory`,
/// `disableStack`, `disableStorage`, `enableReturnData`, `debug`, `limit`, ...)
/// except `timeout`, which reth reads only for JS tracers
/// (`JsTraceInterrupt::new`), or None when the tracer's per-transaction answer
/// could differ from its in-block one (JS tracers, the struct logger, mux).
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

fn internal(err: serde_json::Error) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ErrorCode::InternalError.code(), err.to_string(), None::<()>)
}

impl BlockTraceCache {
    /// A cache over the given operations.
    pub fn new(config: TraceCacheConfig, backend: TraceBackend) -> Self {
        let map = LruCache::unbounded();
        Self {
            config,
            backend,
            lru: Mutex::new(Lru { map, bytes: 0 }),
            stats: TraceCacheStats::default(),
        }
    }

    /// The configuration.
    pub const fn config(&self) -> TraceCacheConfig {
        self.config
    }

    fn cacheable_key(&self, opts: Option<&GethDebugTracingOptions>) -> Option<String> {
        if self.config.max_bytes == 0 {
            return None;
        }
        cache_key(opts?)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Lru> {
        self.lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The entry for a key, created on a miss (its size is charged once known).
    fn entry(&self, key: &Key) -> Entry {
        let mut lru = self.lock();
        if let Some((entry, _)) = lru.map.get(key) {
            return entry.clone();
        }
        while lru.map.len() >= MAX_ENTRIES {
            let Some((_, (_, n))) = lru.map.pop_lru() else {
                break;
            };
            lru.bytes -= n;
        }
        let entry: Entry = Arc::new(OnceCell::new());
        lru.map.put(key.clone(), (entry.clone(), 0));
        entry
    }

    /// Charges a freshly computed entry's size; evicts least recently used
    /// blocks over the bound. Returns false when the block alone exceeds the
    /// bound: its entry is then replaced by an uncacheable marker.
    fn charge(&self, key: &Key, entry: &Entry, bytes: usize) -> bool {
        let mut lru = self.lock();
        let ours = lru
            .map
            .peek(key)
            .is_some_and(|(held, _)| Arc::ptr_eq(held, entry));
        if !ours {
            // Evicted while it was being traced: nothing is held.
            return bytes <= self.config.max_bytes;
        }
        if bytes > self.config.max_bytes {
            let marker: Entry = Arc::new(OnceCell::new_with(Some(Err(()))));
            lru.map.put(key.clone(), (marker, 0));
            self.stats.oversized.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if let Some((_, n)) = lru.map.peek_mut(key) {
            *n = bytes;
        }
        lru.bytes += bytes;
        // The entry just charged is the most recently used one, evicted last.
        while lru.bytes > self.config.max_bytes {
            let Some((_, (_, n))) = lru.map.pop_lru() else {
                break;
            };
            lru.bytes -= n;
        }
        self.stats.bytes.store(lru.bytes as u64, Ordering::Relaxed);
        true
    }

    /// The traces of a canonical block under cacheable options, computed once.
    async fn block_traces(
        &self,
        block_hash: B256,
        key: String,
        opts: &GethDebugTracingOptions,
    ) -> Result<Arc<BlockTraces>, ()> {
        let key = (block_hash, key);
        let entry = self.entry(&key);
        entry
            .get_or_init(|| async {
                self.stats.block_traces.fetch_add(1, Ordering::Relaxed);
                let mut block_opts = opts.clone();
                block_opts.timeout = None;
                let results = (self.backend.trace_block)(block_hash, Some(block_opts))
                    .await
                    .map_err(|_| ())?;
                let traces = BlockTraces::from_results(&results).map_err(|_| ())?;
                drop(results);
                // An oversized block is still answered to its waiters; later
                // requests find the marker and take reth's path.
                self.charge(&key, &entry, traces.bytes());
                Ok(Arc::new(traces))
            })
            .await
            .clone()
    }

    async fn fallback_tx(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        let trace = (self.backend.trace_tx)(hash, opts).await?;
        serde_json::value::to_raw_value(&trace).map_err(internal)
    }

    /// `debug_traceTransaction`, as the JSON text of the result.
    pub async fn trace_transaction(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        let Some(key) = self.cacheable_key(opts.as_ref()) else {
            return self.fallback_tx(hash, opts).await;
        };
        let Some(loc) = (self.backend.locate_tx)(hash).await else {
            return self.fallback_tx(hash, opts).await;
        };
        if loc.block_txs < self.config.min_block_txs {
            return self.fallback_tx(hash, opts).await;
        }
        let traces = self
            .block_traces(
                loc.block_hash,
                key,
                opts.as_ref().expect("a key implies options"),
            )
            .await;
        if let Ok(traces) = traces
            && let Some(CachedItem::Success { result, tx_hash }) = traces.items.get(loc.index)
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
    ) -> Option<Arc<BlockTraces>> {
        let key = self.cacheable_key(opts)?;
        let (block_hash, txs) = (self.backend.locate_block)(block).await?;
        if txs < self.config.min_block_txs {
            return None;
        }
        let traces = self
            .block_traces(block_hash, key, opts.expect("a key implies options"))
            .await
            .ok()?;
        self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Some(traces)
    }

    fn raw_block(results: &[BlockTrace]) -> Result<Box<RawValue>, ErrorObjectOwned> {
        serde_json::value::to_raw_value(results).map_err(internal)
    }

    /// `debug_traceBlockByHash`, as JSON text.
    pub async fn trace_block_by_hash(
        &self,
        hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        if let Some(traces) = self.cached_block(BlockRef::Hash(hash), opts.as_ref()).await {
            return traces.block_json().map_err(internal);
        }
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        Self::raw_block(&(self.backend.trace_block)(hash, opts).await?)
    }

    /// `debug_traceBlockByNumber`, as JSON text: numbered blocks from the
    /// cache, tags as reth answers them.
    pub async fn trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        if let BlockNumberOrTag::Number(number) = block
            && let Some(traces) = self
                .cached_block(BlockRef::Number(number), opts.as_ref())
                .await
        {
            return traces.block_json().map_err(internal);
        }
        self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        Self::raw_block(&(self.backend.trace_block_by_number)(block, opts).await?)
    }

    /// The JSON-RPC module that replaces reth's `debug_traceTransaction`,
    /// `debug_traceBlockByHash` and `debug_traceBlockByNumber`.
    pub fn into_rpc(self: Arc<Self>) -> jsonrpsee::RpcModule<Arc<Self>> {
        let mut module = jsonrpsee::RpcModule::new(self);
        module
            .register_async_method("debug_traceTransaction", |params, cache| async move {
                let mut seq = params.sequence();
                let hash: B256 = seq.next()?;
                let opts: Option<GethDebugTracingOptions> = seq.optional_next()?;
                cache.trace_transaction(hash, opts).await
            })
            .expect("fresh module");
        module
            .register_async_method("debug_traceBlockByHash", |params, cache| async move {
                let mut seq = params.sequence();
                let hash: B256 = seq.next()?;
                let opts: Option<GethDebugTracingOptions> = seq.optional_next()?;
                cache.trace_block_by_hash(hash, opts).await
            })
            .expect("fresh module");
        module
            .register_async_method("debug_traceBlockByNumber", |params, cache| async move {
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
