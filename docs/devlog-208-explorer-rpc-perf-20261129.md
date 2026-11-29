# devlog-208: serving a Blockscout indexer fast (trace cache + concurrent batches)

Date: 2026-11-29. Branch `perf/explorer-rpc` (base: main 34c9867, which includes PR #75's
gzip/deflate request decompression).

## Goal

Blockscout's indexer (`ETHEREUM_JSONRPC_VARIANT=geth`) reads an n42-26 node over JSON-RPC.
n42-rs measured that two things bound the node under that workload
(n42-rs `docs/EXPLORER_RPC_PERF.md`), and fixed both on its side:

1. Blockscout's internal-transaction fetcher sends `debug_traceTransaction` per transaction
   (its default). reth traces transaction `i` by replaying transactions `0..i` of the block
   first, so a block costs O(n^2) executions.
2. jsonrpsee runs the calls of one JSON-RPC batch one after the other. Blockscout sends
   everything as batches of 10-500 calls at a concurrency of 4-10, so the node gives an
   explorer only 4-10 cores.

This lane ports both changes to n42-26 and measures them with n42-rs's load generator.

## Design decisions

- **n42-side only, no reth patch.** Both changes hook public reth extension points:
  the trace cache replaces three `debug_*` methods through `extend_rpc_modules`
  (`TransportRpcModules::replace_configured`), and the batch scheduler is an RPC middleware
  passed to `RpcAddOns` (reth's `RethRpcMiddleware`, which wraps `RpcService`). No
  `patches/reth-*.patch` change and nothing under `../reth`.
- **The trace cache calls reth's own handlers.** A block is traced through
  `DebugApiServer::debug_trace_block_by_hash` on a `DebugApi` from the registry, so the
  replay, the tracer, the tracing permit (`blocking_pool_guard`) and the error values are
  reth's. A transaction's cached result is the one the per-transaction path computes (same
  parent state, same preceding transactions, same tracer and transaction context). Only
  `callTracer`, `flatCallTracer` and `prestateTracer` are cached; the key is the options
  minus `timeout`. JS tracers, the struct logger, blocks under 4 transactions, unknown
  transactions and blocks whose trace failed go to reth's handler unchanged.
- **Whole-block methods share the entries.** Beyond n42-rs, `debug_traceBlockByHash` and
  `debug_traceBlockByNumber` (numbered blocks; tags go to reth) read and fill the same entries,
  so a block traced whole and per transaction (Blockscout's two internal-transaction modes,
  or retries) is replayed once.
- **`trace_block` is not served from the cache.** The parity `trace_*` output comes from a
  different inspector and a different result type (`LocalizedTransactionTrace`); reth already
  answers it in one pass per block, so there is no O(n^2) to remove and nothing to share
  with the geth entries.
- **Batch concurrency defaults to 16** (n42-rs ships 1 and recommends 16).
  `N42_RPC_BATCH_CONCURRENCY=1` restores jsonrpsee's sequential handler exactly (the layer
  then calls the inner `batch`). Single calls and notifications pass through. The batch
  answer is assembled in request order with jsonrpsee's `BatchResponseBuilder` under the
  node's `--rpc.max-response-size` (read from the node config in `main.rs`, not from argv
  as n42-rs does), so an oversized batch gets the same `-32011`.
- **Layer order.** `N42RpcMiddleware` = `Gov5RpcCompatLayer` outside, `ConcurrentBatchLayer`
  inside. The gov5 response normalizer still sees one assembled batch answer, as on main;
  only the scheduling of the calls beneath it changes. reth's metrics layer stays outside
  both, so `calls_batched_total` etc. are counted as before.

Alternatives considered: patching reth's `DebugApi::debug_trace_transaction` to use a block
cache (a reth patch, heavier to carry), and a tower HTTP layer that splits batches (would
lose jsonrpsee's per-call middleware and the size bound). Neither was needed.

## Implementation

| Piece | Where |
|---|---|
| Block trace cache (`BlockTraceCache`, `TraceBackend`, `TraceCacheConfig`, `cache_key`) | `crates/n42-node/src/trace_cache.rs` |
| Its tests (8: reuse, single flight, key, fallbacks, failure memo, LRU eviction, block methods sharing entries, JSON-RPC surface) | `crates/n42-node/src/trace_cache_tests.rs` |
| `ConcurrentBatchLayer` and `N42RpcMiddleware` (+3 tests on a real jsonrpsee server: peak concurrency = limit with identical answers, errors/notifications/size bound, default 16) | `crates/n42-node/src/rpc_batch.rs` |
| `N42Node::with_rpc_batches`, add-ons middleware type | `crates/n42-node/src/node.rs` |
| Wiring: batch limit + `--rpc.max-response-size`; the cache's locate/trace closures, installed when the `debug` namespace is served | `bin/n42-node/src/main.rs` |
| New deps: `reth-rpc-api` (workspace path dep), `alloy-rpc-types-trace` 2.5, `futures` 0.3 in n42-node | `Cargo.toml`, crate manifests |

Knobs: `N42_TRACE_BLOCK_CACHE_TXS` (cached transaction results, default 200,000; 0 turns the
cache off), `N42_TRACE_BLOCK_CACHE_MIN_TXS` (default 4), `N42_RPC_BATCH_CONCURRENCY`
(default 16). Start-up log lines: `JSON-RPC batch calls run concurrently ... limit=16` and
`debug_traceTransaction answered from block traces ... max_txs=200000`.

Lookups: a transaction via `transaction_by_hash_with_meta` + `block_body_indices`, a block
via `block_number`/`block_hash` + `block_body_indices`, each on `spawn_blocking`.
Concurrent requests for one block wait on one `tokio::sync::OnceCell`.

## Measurement

### Setup

- Chain: no existing 4242 datadir with transactions was found under `/data/n42-build` (the
  n42-26 datadirs there are profile-1 chain 1144 fleet members). Generated one: a single
  validator from base main on the `scripts/testnet.sh` genesis (chain 4242, 5,000 funded
  accounts, the `0xC042` storage-burner contract), 1 s blocks, `n42-stress --target-tps 1000
  --accounts 400 --erc20-ratio 30` for 300 s: 404 blocks, ~1,000 transactions each (70% transfers,
  30% contract calls). 130 MB.
- Serving node: the validator stopped, its `el/` and consensus dirs reflinked
  (`cp -a --reflink=always`) to a serve directory, one node started with no validator key
  (the chain stands still; every request is a read), `--http.api eth,net,web3,txpool,debug,trace
  --ws`, all other flags default, `taskset -c 100-127`. Base main 34c9867 and the branch
  binary served the same copy, one after the other.
- Load: n42-rs `scripts/explorer-load.py` (origin/main), sparse range = blocks 150-349
  (200 blocks, 199,500 transactions, 899-1,016 a block), every fetcher alone at Blockscout's
  default batch x concurrency, `--pid` for node CPU, load generator on `taskset -c 100-127`.
  Each fetcher 5 runs (base: 6, one cold), medians; trace-tx one run capped at 40 s.
- Host shared with other lanes: loadavg 13 during the base runs, 23-26 during the branch runs.

### Results (calls/s, blocks/s in brackets; node cores)

| fetcher (batch x conc) | main | branch | ratio |
|---|---|---|---|
| blocks `eth_getBlockByNumber` (10x10) | 2,723 (2,723) 6.6 | 3,272 (3,272) 9.7 | 1.20x |
| receipts `eth_getTransactionReceipt` (250x10) | 134,814 (135) 9.9 | 184,320 (185) 17.6 | 1.37x |
| block-receipts `eth_getBlockReceipts` (10x10) | 2,433 (2,433) 6.3 | 2,644 (2,644) 8.8 | 1.09x |
| **trace-tx** `debug_traceTransaction` callTracer (10x4), cold cache | **3,174 (3.19)** 4.0 | **96,595 (96.8)** 5.7 | **30x** |
| trace-block `debug_traceBlockByNumber` callTracer (10x4), cold cache | 923 (923) 3.5 | 2,151 (2,151) 13.1 | 2.3x |
| trace-block, repeated (entries cached) | 923 | 4,594 | 5.0x |
| balances `eth_getBalance` historical (500x4) | 130,165 (633) 4.0 | 198,018 (964) 11.6 | 1.52x |
| tokens `eth_call` historical (100x10) | 195,800 (953) 9.6 | 210,617 (1,025) 13.8 | 1.08x |
| code `eth_getCode` (50x4) | 108,508 (5,425) 3.5 | 157,854 (7,893) 9.8 | 1.45x |

trace-tx decomposed (each on a fresh node, cold cache):

| configuration | trace-tx calls/s | node cores |
|---|---|---|
| main | 3,174 | 4.0 |
| branch, cache off, batch 16 (`N42_TRACE_BLOCK_CACHE_TXS=0`) | 12,844 | 20.2 |
| branch, cache on, batch 1 (`N42_RPC_BATCH_CONCURRENCY=1`) | 89,331 | 2.7 |
| branch, both (default) | 96,595 | 5.7 |

Reading it: the trace cache is the change that matters for Blockscout's default
internal-transaction fetcher (3.2 -> 97 blocks/s at ~1,000 transactions a block, at a
fraction of the CPU). Concurrency alone buys 4x there by burning 5x the cores. The other
fetchers gain 1.1-1.5x from concurrent batches. On this chain most fetchers finish the whole
200-block range in 0.04-1.5 s, so their numbers carry client start-up and short-run noise and
understate the steady-state gain n42-rs measured on a 15M-transaction chain (receipts and
balances 2.2-2.7x); the branch also ran under twice the host load.

### Byte-identity

- `explorer-load.py dump` (two batches of every fetcher on sample blocks): byte-identical
  between main and branch.
- A trace sample modelled on n42-rs's `trace-sample.py`, extended to the block methods: for
  4 blocks (150, 151, 250, 349), `debug_traceTransaction` for the first 12 and last 3
  transactions as one batch, and `debug_traceBlockByNumber` and `debug_traceBlockByHash`,
  each under `callTracer{timeout: 5s}`, `prestateTracer`, `flatCallTracer` and
  `callTracer{withLog: true}`: 272 raw answers (kept as the server's bytes, not re-encoded),
  byte-identical between main and branch, both when the cache is filled by the
  per-transaction path first and when it is filled by `debug_traceBlockByNumber` first.

## Problems and fixes

- `DebugApi` has inherent methods named like the server trait's
  (`debug_trace_transaction(hash, GethDebugTracingOptions) -> EthApiError`); method syntax
  picked those. Called through `DebugApiServer::...` (UFCS) so the cache gets reth's
  JSON-RPC handlers and error objects.
- The block trace function takes `Option<GethDebugTracingOptions>` so a fallback for a
  request without options reaches reth with `None`, exactly as the request had it.
- `n42-stress --accounts 2000` failed against a single node while syncing nonces (non-JSON
  answers past the connection limit); 400 accounts were enough for 1,000 tx/s.
- A non-validating node on a copied datadir refuses to start without the consensus snapshot
  (`refusing to start consensus on reth block N without a valid consensus snapshot`); the
  consensus directory is reflinked with the execution datadir.

## Status

- [x] Block trace cache for `debug_traceTransaction`, `debug_traceBlockByHash`,
      `debug_traceBlockByNumber` (n42 side, no reth patch)
- [x] Concurrent JSON-RPC batches, default 16, under the gov5 compat layer
- [x] Unit tests (11 new), clippy `-D warnings` clean on n42-node / n42-node-bin
- [x] explorer-load.py before/after, every fetcher, sparse range
- [x] Byte-identity under four tracer configurations and the explorer dump
- [ ] Live Blockscout v12.1 indexer run: deferred (no docker run in this lane; /data is
      shared and near full)
- [ ] Dense range (~20k transactions a block) not measured on n42-26

## Next steps

- Run a real Blockscout v12.1 indexer against a 4242 node with and without the branch and
  report indexed blocks/s.
- Measure a dense range and a contract-heavy chain (deeper call trees make cached results
  larger; `N42_TRACE_BLOCK_CACHE_TXS` bounds them by transactions, not bytes).
- n42-rs found a 1 GB RocksDB block cache (`--db.rocksdb-block-cache-size`) worth 1.5-2x
  on tracing and `--rpc.max-response-size 1024` needed for dense `eth_getBlockReceipts`
  batches; check both on n42-26 for an explorer-serving preset.
