# devlog-249: 21st reth patch — blocks found by number keep their stored hash (2026-12-06)

## Problem

On a Profile-1 node, `eth_call`, `eth_estimateGas`, `eth_createAccessList`,
`debug_traceCall` and `trace_call` failed with -32001
`block not found: hash <h>` at every block number, at `earliest`, and at
`latest`, `safe` and `finalized`. Calls at `{blockHash}` and at `pending`
worked. The analysis is kept outside the repository
(`/data/n42-build/mx7702/eth-call-bug.md`).

- reth's `ConsistentProvider::sealed_header_by_number_or_tag` handled the
  `Number` and `Earliest` arms as `header_by_number` followed by
  `SealedHeader::seal_slow`, which hashes the stored header again. The
  `Latest`/`Safe`/`Finalized` arms and the hash id carry the stored hash.
- On Profile 1 the canonical block hash is the native gov5-form hash, not
  keccak(rlp(stored Engine-form header)). `evm_env_at` (rpc-eth-api
  `helpers/state.rs`) returns that recomputed hash as the state id, and
  `spawn_with_call_at` (`helpers/call.rs`) looks the state up by a hash that
  names no block.
- The committed-head middleware (`committed_rpc.rs`) rewrites `latest`, and
  since #129 `safe`/`finalized`, to numbers, so the tags take the same path.

## Design

- One new patch, `patches/reth-sealed-header-stored-hash.patch` (reth commit
  `ef6a5f48` on top of `61b79664`), 21st in the series. Both arms now return
  `self.sealed_header(num)`, which already carries the stored hash: in memory
  via `clone_sealed_header()`, on disk via the static-file hash column. No
  middleware change is needed, and every method that reaches `evm_env_at` or
  `sealed_header_by_id` with a number is fixed at once (`eth_callBundle`
  included). Where hash == keccak(rlp(header)) nothing changes.
- Considered: rewriting `latest`/`safe`/`finalized` to `{"blockHash": ...}` in
  the middleware. It would leave explicit numbers broken, so it was not done.
- The same patch fixes `eth_getLogs` (reth `rpc/src/eth/filter.rs`): the last
  header of a range window, and a header not followed by its child, got its
  hash from `header.hash_slow()`. On Profile 1 the receipts lookup by that hash
  failed ("pruned history unavailable"); the test below reproduced this. It
  now reads the stored canonical hash (`block_hash(number)`), and computes the
  hash only if none is stored.

## Sweep of hash re-derivation in the reth tree (non-test code)

Every `seal_slow` / `hash_slow` / `new_unhashed` on a header or block in the
reth tree at `ef6a5f48`, excluding `#[cfg(test)]` modules, test utilities and
bytecode hashes:

| Site | What | Status |
|------|------|--------|
| `storage/provider/src/providers/consistent.rs` `sealed_header_by_number_or_tag` `Number` | `header_by_number` + `seal_slow`; feeds `evm_env_at`, `sealed_header_by_id`, `eth_callBundle` | fixed |
| same, `Earliest` | as above | fixed |
| `rpc/rpc/src/eth/filter.rs` `get_logs_in_block_range_inner` | `hash_slow` of the last or non-consecutive header in `eth_getLogs` | fixed |
| `storage/storage-api/src/block.rs` default `BlockReaderIdExt::sealed_header_by_number_or_tag` | `seal_slow`; overridden by `BlockchainProvider`/`ConsistentProvider`, used only by `RpcBlockchainProvider`, `NoopProvider`, mocks | not reachable on Profile 1 |
| `transaction-pool/src/maintain.rs:146` | start-up `header_by_number_or_tag(Latest)` + `seal_slow` as `last_seen_block_hash` | reachable, follow-up: the first commit after a restart sees the pool as drifted and reloads its senders' accounts once; no wrong answer |
| `rpc/rpc-engine-api/src/engine_api.rs:941` | `hash_slow` in `engine_getPayloadBodies*`; the hash only attaches BALs | not reachable on Profile 1 (auth RPC, no external CL, no BAL) |
| `rpc/rpc-engine-api/src/reth_engine_api.rs:46` | `reth_newPayload` from request RLP | not reachable on Profile 1 (and not a stored header) |
| `rpc/rpc-eth-api/src/helpers/block.rs:242` | uncle header `new_unhashed` | not reachable on Profile 1 (no ommers) |
| `evm/execution-types/src/chain.rs:663` | `Chain` bincode decode `new_unhashed` (ExEx WAL) | not reachable on Profile 1 (no ExEx) |
| `stages/stages/src/stages/merkle.rs:362,427` | `seal_slow` of the target header for a state-root error | not reachable on Profile 1 (pipeline merkle stage; error text only) |
| `engine/util/src/reorg.rs:264` | debug reorg stream | not reachable on Profile 1 (debug option) |
| `node/ethstats/src/ethstats.rs:420` | block hash in ethstats reports | not reachable on Profile 1 (ethstats not configured) |
| `chainspec/src/spec.rs:252` | genesis header `seal_slow` from a plain genesis | not reachable on Profile 1 (`profile1_chain_spec` sets the native genesis hash) |
| `cli/commands/src/init_state/mod.rs:91` | `init-state` header hash default | not reachable on Profile 1 (offline CLI; an explicit hash can be given) |
| `era-utils` `history.rs:691,695`, `export/mod.rs:274` | ERA import/export | not reachable on Profile 1 |
| `net/p2p/src/full_block.rs`, `net/downloaders` (`file_client.rs`, `headers/reverse_headers.rs`), `net/network/src/session/active.rs`, `node/core/src/utils.rs:46`, `stages/.../headers.rs:129` | headers from peers or files, not storage | not reachable on Profile 1 (reth p2p sync unused) |
| `ethereum/payload/src/validator.rs:100,102` | Engine payload to block | not a stored header (Profile 1 uses `N42EngineValidator`) |
| `ethereum/node/src/snap/*`, `snap-sync` | snap sync | not reachable on Profile 1 |

Checked and already correct: `DatabaseProvider::sealed_header` /
`sealed_headers_while` (delegate to the static-file provider, which returns
`SealedHeader::new(header, stored_hash)` in `static_file/jar.rs` and
`manager.rs`), the in-memory chain (`clone_sealed_header()` of the block as
inserted), `ConsistentProvider::sealed_header` / `sealed_headers_range`,
`sealed_header_by_id(Hash)` and `HeaderProvider::sealed_header_by_hash` (use
the requested hash), `BlockchainProvider`'s `BlockReaderIdExt` (delegates to
`ConsistentProvider`), and `gas_oracle` (only `Latest`).

## Tests

- reth `reth-provider`:
  `consistent::tests::test_sealed_header_by_number_or_tag_keeps_stored_hash`.
  Five blocks resealed with hash `0xa0..`-`0xa4..` (each child names its parent
  by that hash), blocks 0-2 persisted and 3-4 in `canonical_in_memory_state`.
  Asserts `sealed_header_by_number_or_tag(Number)`, `sealed_header_by_id`
  and `BlockchainProvider`'s answer equal the stored hash for every block,
  and the same for `Earliest`. It fails without the fix (block 0 comes back
  with its keccak hash).
- n42-node `profile1_import::a_profile1_chain_imports_through_reth_and_becomes_canonical`,
  extended. After the Profile-1 chain is persisted, blocks 1-2 are dropped from
  memory (block 3 stays there), safe = 2 and finalized = 1. reth's
  `EthApi` (N42 converter), `EthFilter`, `DebugApi` and `TraceApi` run over the
  provider as one JSON-RPC module. `eth_call`, `eth_estimateGas`,
  `eth_createAccessList`, `debug_traceCall` and `trace_call` are called at
  every number, `earliest`, `latest`, `safe`, `finalized` and `{blockHash}`.
  Each answer succeeds and equals the answer at `{blockHash}` of the same
  block. `eth_getLogs` over `0..=3` and `1..=2` returns block 1's log under
  its stored hash. Without the fix the test fails with the production error
  (`eth_call at "0x0": -32001 block not found: hash 0x29a1...`), and without
  the filter change with `eth_getLogs 0..=3: pruned history unavailable`.
- The committed-head middleware is not in this test: it sends `latest`,
  `safe` and `finalized` to reth as numbers, which the number ids cover.

## Series bookkeeping

`reth-source.lock` (adapted `ef6a5f48`, 21st entry),
`scripts/apply-reth-patches.sh` (name and adapted default),
`scripts/test_apply_reth_patches.py`, `CLAUDE.md`, `README.md` and the
DEVLOG line of devlog-186 move to 21 patches. The series applied to a clean
v2.11.0 checkout gives the adapted tree (`2f80f22d`), and
`check-reth-source.sh` passes on both.

## Observation (not changed)

The Profile-1 test chain's only log is in block 1, while the non-zero
`logs_bloom` is in block 2's stored header. Profile-1 headers carry the
parent's execution fields, which suggests the stored bloom is one block late.
An unfiltered `eth_getLogs` matches every bloom and is unaffected. If the
offset is real, an address or topic filter would test block N's receipts
against block N+1's bloom. Not verified here; follow-up.

## Status and next steps

- [x] reth patch, lock, applier, docs
- [x] reth unit test, n42-node RPC regression test
- [ ] Follow-up: pool maintenance start-up hash (`maintain.rs:146`)
- [ ] Follow-up: the Profile-1 `logs_bloom` offset with filtered `eth_getLogs`
