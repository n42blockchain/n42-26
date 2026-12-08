# devlog-258: the Profile-1 RPC compat layer only strips `blockTimestamp`

Date: 2026-12-08. Branch `fix/rpc-compat-empty-logs`, base main 104df49c.

## Finding (mx7702b, cells 7c/7d, and the review of this PR)

`Gov5RpcCompatLayer` (crates/n42-node/src/rpc_compat.rs) reshaped reth's responses to an older gov5 JSON form:
- an empty receipt `logs` became `null`;
- an empty `topics` became `null`;
- top-level `eth_getLogs` / filter results had `data: "0x"` rewritten to `""` and the indexes to JSON numbers.

gov5 has since moved to Ethereum's JSON form. Both commits are ancestors of the chain-94 pin 3fc75ccb:
- c318cca6 ("eth_getBlockReceipts returns empty logs array, not null"): an empty receipt `logs` is `[]` in `eth_getTransactionReceipt` (`internal/api/api_transaction.go:366`) and `eth_getBlockReceipts` (`internal/api/blockscout.go:383`).
- 6f941136 ("serve logs in Ethereum's JSON form"): `avmtypes.Log.MarshalJSON` (`common/avmtypes/logs.go`) serves:
  - `topics: []` for a LOG0, never `null`;
  - hex `data`;
  - hex `transactionIndex` / `logIndex`.

  `eth_getLogs`, `eth_getFilterLogs`, `eth_getFilterChanges` and subscriptions now return `[]*avmtypes.Log` (`internal/api/filters/api.go:413, 472, 562`).

n42-rs serves the same shape. Every rewrite except the `blockTimestamp` strip therefore made n42-26 the only client that differed. mx7702b's receipt check had to treat `null` and `[]` as equal (check7cd.py).

The first version of this PR dropped only the `logs` rewrite. The independent review found the `topics` and top-level log rewrites were stale too (6f941136), so the PR removes them as well.

## Change

- `normalize_gov5_result` now only strips `blockTimestamp`, recursively, from every `eth_*` result. gov5 has no such field.
- `normalize_top_level_logs` and `normalize_log_quantity` are removed.
- Tests:
  - `keeps_ethereum_log_shape_in_receipts_and_top_level_logs` replaces the two tests that encoded the old shape;
  - the mixed-batch test expects `logs: []` and `topics: []`.

## Status

- `cargo test -p n42-node --lib rpc_compat` passes (6 tests).
- clippy `-D warnings` is clean.
- This is response shape only, with no consensus or commitment change.

## Known, not in this PR

- `eth_subscription` log notifications are not passed through `call`. They likely still carry reth's `blockTimestamp`. This predates the PR.
- Subscriptions are part of the WS log-delivery follow-up.
