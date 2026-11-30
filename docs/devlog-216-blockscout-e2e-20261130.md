# devlog-216: Blockscout 9.0.2 end to end against an n42-26 node

Date: 2026-11-30. Branch `fix/blockscout-env-call-tracer`.

## Goal

devlog-208 measured #79 (block trace cache and concurrent batches) with a load generator that sends
Blockscout's RPC patterns, not with Blockscout itself. This run puts a real Blockscout indexer on a
loaded chain-4242 node, with main before #79 (`bf05ab3`) and with current main (`76671b08c`), and
fixes what the run found in `docker/blockscout.env`.

## Setup

- **Chain.** The `scripts/testnet.sh` genesis (chain 4242, 5,000 funded accounts). 0xC042 holds a
  minimal token: any call mints 1 to the caller and emits `Transfer(0, caller, 1)`, and
  `balanceOf` is answered. This gives Blockscout's token and token-balance fetchers work.
  - One validator, 1 s blocks, `n42-stress --target-tps 1000 --accounts 400 --erc20-ratio 30` for 300 s.
  - Result: 328 blocks, 302,000 txs (~1,000 a block, 30% token calls), 90,600 token transfers.
- **Legs.** Each leg serves a reflinked copy of that datadir from one validator on the binary
  under test, with a fresh Postgres 16 and `ghcr.io/blockscout/blockscout:9.0.2` indexing from block 1.
  - Catch-up is measured until the whole history is indexed: blocks, internal txs, coin and token balances.
  - Then 10 min of live load at 30 tx/s (30% token calls).
  - Node head and Blockscout's tables are sampled every 5 s.
  - Each binary runs with Blockscout's default per-transaction tracing and with
    `ETHEREUM_JSONRPC_GETH_TRACE_BY_BLOCK=true`.
- **Location.** Scripts, configs and per-leg results are on the build host under
  `/data/n42-build/audit-notes/explorer-e2e/` (README.md there has the full table).

## Results

Seconds from Blockscout start until the history is fully indexed:

| node | tracing | blocks | coin balances | internal txs (= catch-up) |
|---|---|---|---|---|
| bf05ab3 (before #79) | per transaction | 45 | 120-125 | 205-215 |
| 76671b08c (main) | per transaction | 45 | 115-130 | 145-150 |
| bf05ab3 | by block | 45 | 130 | 150 |
| 76671b08c | by block | 45 | 120 | 145 |

Under 30 tx/s live load:

- Blockscout stayed on the head block on every leg.
- The internal-transaction fetcher trailed by 1-3 blocks.
- Token balances had no backlog.
- Neither side had RPC errors or timeouts, and the node logged no ERROR lines.

Reading:

- With Blockscout's default per-transaction tracing, main indexes internal transactions ~30% sooner.
- By-block tracing makes both binaries equal: it has no per-transaction O(n²) replay to remove.
- At this size Blockscout's own fetcher pipeline bounds catch-up, not the node. devlog-208's
  explorer-load.py runs, which drive the node directly, show the node-side gap (3.2 -> 97 blocks/s
  for trace-tx). A denser or longer chain would widen the Blockscout-visible gap; that was not measured.

## Problems and fixes

- **`INDEXER_INTERNAL_TRANSACTIONS_TRACER_TYPE=callTracer`** was a wrong value.
  - Blockscout 9.0.2 names the tracer `call_tracer`; it is the default in `config/runtime.exs`.
  - `EthereumJSONRPC.Geth.prepare_calls/1` parses callTracer frames only when the setting is `"call_tracer"`.
  - With `callTracer` Blockscout still sends `{"tracer":"callTracer"}` but skips that parser, so every
    internal-transaction batch failed with `BadMapError` ("expected a map, got: {"from", ...}").
  - It went unnoticed because the same file disabled the fetcher. Fixed to `call_tracer`.
- **`INDEXER_DISABLE_INTERNAL_TRANSACTIONS_FETCHER=true`** had been set since the file's first commit
  (c442216, 2026-02-19), with the note that `debug_traceBlockByNumber` fails on genesis and some custom blocks.
  - `FIRST_BLOCK=1` already keeps genesis out.
  - Every leg here indexed all 302,000 transactions' internal transactions with the fetcher on.
  - The fetcher is now on.
- **n42-stress at low rates** sends one batch a second of `min(batch-size, max(2 x target-tps, 50))`
  transactions. So `--target-tps 30` sends 60 tx/s; `--batch-size 30` is needed for 30 tx/s.

## Status

- [x] Blockscout 9.0.2 end to end, before and after #79, per-transaction and by-block tracing
- [x] Catch-up, head lag under 30 tx/s, and errors on both sides
- [x] `docker/blockscout.env`: `call_tracer`, internal-transaction fetcher on

## Next steps

- The same harness against gov5 and rs nodes. It needs their launch command, the `debug` namespace
  with callTracer, WS `newHeads`, and a large enough `--rpc.max-response-size`.
- A dense range (~20k transactions a block) and a longer history, where the node is more likely to bound catch-up.
