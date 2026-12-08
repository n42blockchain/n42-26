# devlog-258: empty receipt `logs` stays `[]` on Profile 1

Date: 2026-12-08. Branch `fix/rpc-compat-empty-logs`, base main 104df49c.

## Finding (mx7702b, cells 7c/7d)

`Gov5RpcCompatLayer` (crates/n42-node/src/rpc_compat.rs) rewrote an empty receipt `logs` list from `[]` to `null` to match gov5's old receipt shape.

gov5 changed this at 3fc75ccb: `internal/api/api_transaction.go` now serves `"logs": []`, which is geth's shape. n42-rs serves `[]` too. On the chain-94 pins, n42-26 was the only client that answered `null`. The mx7702b receipt check therefore had to treat `null` and `[]` as equal (check7cd.py).

## Change

- Drop the receipt `logs` → `null` rewrite.
- Unchanged:
  - `blockTimestamp` is still stripped, because gov5 emits no such field.
  - An empty `topics` list inside a receipt log is still `null`, because gov5's `FromastLog` builds a nil slice.
  - The top-level `eth_getLogs` normalization (empty data `""`, numeric indexes) is unchanged.
- Tests:
  - `normalizes_empty_receipt_logs_without_changing_top_level_log_results` becomes `keeps_empty_receipt_logs_and_top_level_log_results`;
  - the mixed-batch test expects `"logs": []`.

## Status

- `cargo test -p n42-node --lib rpc_compat` passes (7 tests).
- clippy `-D warnings` is clean.
- This is response shape only, with no consensus or commitment change.
