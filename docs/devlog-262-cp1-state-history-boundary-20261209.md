# devlog-262: snapshot state history starts at the snapshot (state reads at a block number)

Date: 2026-12-09. Branch `fix/rpc-state-at-number` (PR #151), based on main 104df49c.

## Problem

mxrp path 2 ran the 7-validator n7h replay on the final pins. gov5's S2 state check found that on n42-26 m5/m6, JSON-RPC state reads at an explicit block number above the CP1 pivot returned empty values, without an error:

- `eth_getCode` returned `0x`;
- `eth_getStorageAt` returned 0;
- `eth_call` returned `0x` or 0 (ERC-20 `allowance`, the EIP-2935 history contract);
- `eth_getTransactionCount` returned 0.

Reads at `latest` were correct. So were balances of accounts that the load touched after the pivot.

Evidence is in `/data/blockchain/gov5-work/tmp/mxrp/check-14741721-14742064.json`: 438 wrong items at heights 14,741,725 (the pivot) and 14,742,064. Consensus was not affected: S1 found 0 diverged heights.

## Root cause

A node started from a snapshot at block P holds P's state in the state tables. It has changesets and history indices only for blocks above P, because the inits write empty changesets up to P. This applies to both the CP1 bundle init and the native snapshot init (`gov5_init`).

reth v2.11 reads the state at an older block through `OverlayStateProvider`'s historical fallback. That fallback resolves a key through the history index, using the `AccountHistory` / `StorageHistory` prune checkpoints as the lower boundary:

- **A key with no index entry** (no block above P changed it):
  - with a boundary: read from the state tables;
  - without one: `NotYetWritten`, which comes back as an empty account or a zero slot.
- **A key first changed at some B > P:** the overlay provider reads B's changeset, which holds the value before B. This was already correct without a boundary; the integration test checks it.

Neither init wrote the checkpoints. So at every block below the head, every snapshot key that was not changed after P read as never written. Those keys are the contracts' code and nonces, and untouched storage.

The QMDB exact-block adapter did not cover these reads either. Its read views exist only for recent blocks; outside them it passes the read to the provider it wraps.

## Fix

**New `n42_node::cp1_history::mark_history_from_snapshot(provider, P)`.**
- It saves `PruneCheckpoint::pruned_through(P)` for both history segments.
- It keeps an existing checkpoint at or above P and never lowers one.
- This is reth's own representation of a node with no history below a block. reth's snap sync writes the same checkpoints at its pivot.

**Where it is called.**
- In `n42-init-snapshot`, for both the CP1 init and the native snapshot init, inside the same RW transaction that writes the stage checkpoints.
- At node start, through `backfill_history_boundary`, called from `on_component_initialized` before the engine and the RPC start. This repairs datadirs that were initialised before this fix. It picks the boundary as follows:
  - **CP1 datadir:** the pivot from `cp1-anchor.json`.
  - **Native-chain datadir without a CP1 record:** `native_snapshot_head`.
    - The native init writes reth's dummy chain (`setup_without_evm`): headers 1..N-1 are stored with hash zero, and N is the first block stored with its real hash.
    - If block 1's hash is zero, a binary search finds N. This is exact even after the node has appended blocks above N.
    - On a datadir synced from genesis, block 1 has its real hash, so the backfill does nothing.
  - **Profile-1 datadir without a CP1 record:** left alone.
  - The backfill is idempotent. It logs `snapshot datadir: state history recorded as starting at the snapshot` only when it writes.
  - A native snapshot taken at N = 1 has no dummy chain and is not detected. No such datadir exists.

**What reads at a number return now.**
- **At P and above:** exact values. A key unchanged since P comes from the state tables; a key changed after P comes from its first changeset.
- **Below P on CP1 nodes only, from the methods CP1 section 7 gates** (`eth_getBalance`, `eth_getTransactionCount`, `eth_getCode`, `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_getAccount*`, `debug_traceCall`, `eth_getStorageAt`, `eth_getProof`, and the block and log methods): `-32010 "block below the snapshot"`. The gate answers these before reth runs. The gate exists only on CP1 (Profile-1) nodes; a native snapshot node has no such gate, so below its snapshot head N every state method gets reth's pruned-history error (4444 / insufficient changesets) instead — still an error, never an empty value. Block and log methods below N on native nodes still see reth's dummy headers; that predates this change and is not covered here.
- **Below P, from state methods the gate does not cover** (`eth_simulateV1`, `eth_callMany`, `trace_call*`, `debug_traceCallMany` and other `debug_*` state methods): reth's own error, never an empty value.
  - The overlay refuses to revert below the boundary with `InsufficientChangesets`. reth's RPC maps that to 4444 "pruned history unavailable"; it does the same for `StateAtBlockPruned`.
  - Measured on the repro: `eth_callMany` → 4444. `eth_simulateV1` maps the provider error through its own path → -32603 "insufficient changesets to revert to block #14741724". That is an error, not data.
  - The repro node does not expose the `trace_` and `debug_` namespaces.

No reth patch is needed, and the reth tree stays clean.

## Alternatives considered

- **Serve every historical read from QMDB.** QMDB keeps only recent read views, so this would not be exact for older blocks.
- **Refuse every read at a number below the head.** This discards state that reth can derive exactly from the changesets.
- **Patch reth so a missing index entry means "plain state".** This would change reth's semantics for non-snapshot nodes. The checkpoint is the existing, scoped mechanism.
- **Detect native snapshots from stage checkpoints.** The stage checkpoints advance as the node runs, so they do not identify N. The dummy-header hash does.

## Tests

- **`cp1_history` unit tests:**
  - `marks_both_history_segments_once_and_never_lowers`.
  - `an_unchanged_snapshot_key_is_read_from_plain_state_not_as_unwritten`: reth's `history_info` returns `NotYetWritten` without the boundary and `MaybeInPlainState` with it.
  - `the_start_backfill_needs_a_record_or_a_native_snapshot`: on a datadir synced from genesis, or with no record, the backfill writes nothing. With a CP1 record it writes once, then does nothing.
- **`crates/n42-node/tests/cp1_history_overlay.rs`** goes through `BlockchainProvider::history_by_block_number`, which is the `OverlayStateProvider` the RPC uses. The datadir holds blocks 0..=P with the state at P and no history, then blocks P+1..=H saved with `save_blocks`. Block B changes Y and creates Z.
  - Without the boundary, X reads empty. That is the mxrp failure.
  - With the boundary, at every height from P to H:
    - X has its P value;
    - Y has its P value before B and the new value from B;
    - Z is `None` before B.
  - At P-1 the read is refused.
- **`n42-init-snapshot` tests:**
  - The CP1 init test now also checks that the init writes `pruned_through(P)` for both segments.
  - `a_native_snapshot_datadir_gets_its_history_boundary_at_start` builds the datadir with reth's real `setup_without_evm`, head 6, then real blocks 7..=9. It checks that the start detects N = 6, writes the boundary once, and leaves a Profile-1 chain without a record alone.
- **Repro** on a reflink copy of mxrp p2 m6, running as a keyless follower with no peers:
  - pin 104df49c: 438 of 438 evidence items wrong;
  - this branch, on a fresh copy: the start backfill wrote `start=14741725 cp1=true` once, then 438 of 438 items matched gov5's values, with 0 ERROR lines;
  - a fresh CP1 init from the bundle with this branch writes the checkpoints at init.

## Follow-up

- **Not covered by this fix:** `eth_newFilter` and `trace_filter` with ranges below P. They are log and trace filters, not state reads, and the gate does not bound them; this predates the fix. Track separately.
- `eth_getProof` at a number is unchanged: it was refused before and is still refused.
