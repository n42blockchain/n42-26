# devlog-262: CP1 state history starts at the snapshot (state reads at a block number)

Date: 2026-12-09. Branch `fix/rpc-state-at-number`, based on main 104df49c.

## Problem

In mxrp path 2 (7-validator n7h replay, final pins), gov5's S2 state check found wrong answers on n42-26 m5/m6. The JSON-RPC state reads at an explicit block number above the CP1 pivot returned empty values, with no error:
- `eth_getCode` returned `0x`;
- `eth_getStorageAt` returned 0;
- `eth_call` returned `0x` or 0 (ERC-20 `allowance`, the EIP-2935 history contract);
- `eth_getTransactionCount` returned 0.

Reads at `latest` were correct. So were balances of accounts the load had touched.

Evidence: `/data/blockchain/gov5-work/tmp/mxrp/check-14741721-14742064.json`, with 438 wrong items at heights 14,741,725 (the pivot) and 14,742,064. Consensus was not affected: S1 found 0 diverged heights.

## Root cause

A CP1 node holds the pivot's state in the state tables. It has changesets and history indices only for blocks above P (the init writes empty changesets up to P).

reth v2.11 reads the state at an older block through `OverlayStateProvider`'s historical fallback, which resolves a key via the history index (`history_info`):
- **No index entry:**
  - with a pruning boundary: `MaybeInPlainState`, read from plain state;
  - without one: `NotYetWritten`, which gives an empty account or a zero slot.
- **First index entry after the requested block (a key first changed after it):**
  - with a boundary: that entry's changeset (the value before the change);
  - without one: `NotYetWritten`.

The boundary comes from the `AccountHistory` / `StorageHistory` prune checkpoints, which the CP1 init never wrote. So every key the snapshot holds was read as "never written" at any block below the head. The QMDB exact-block adapter did not cover these reads either: its read views exist only for recent blocks, and outside them it returns the wrapped provider.

## Fix

- **New `n42_node::cp1_history::mark_history_from_snapshot(provider, P)`:**
  - saves `PruneCheckpoint::pruned_through(P)` for `AccountHistory` and `StorageHistory`;
  - keeps an existing checkpoint at or above P;
  - returns whether it wrote one.

  This is reth's own semantics for a node without history below a block. reth's snap sync writes the same checkpoints at its pivot.
- **Where it is applied:**
  - `n42-init-snapshot`: the CP1 init and the native snapshot init, in the same RW transaction as the stage checkpoints.
  - `n42-node` start (`on_component_initialized`, before the engine and RPC start): a Profile-1 node with a CP1 record writes the checkpoints if they are missing. This repairs datadirs initialised before the fix and logs `CP1: state history recorded as starting at the pivot`.
- **What reads now return:**
  - at P and above: exact values. Unchanged keys come from plain state; keys changed after P come from their first changeset.
  - below P: `StateAtBlockPruned`. CP1 section 7's RPC layer already answers those with -32010 before the provider is read.
- **No reth patch.** The reth tree stays clean.

## Alternatives considered

- **Serve every historical read from QMDB:** QMDB keeps only recent read views, so this is not exact for older blocks.
- **Refuse every read at a number below the head:** this throws away state reth can derive exactly from the changesets.
- **A reth patch to treat "no index entry" as plain state:** that would change reth's semantics for non-CP1 nodes. The checkpoint is the existing, scoped mechanism.

## Tests

- `cp1_history::tests::marks_both_history_segments_once_and_never_lowers`.
- `cp1_history::tests::an_unchanged_snapshot_key_is_read_from_plain_state_not_as_unwritten`: without the checkpoint, reth's `account_history_info` / `storage_history_info` return `NotYetWritten`; with it, `MaybeInPlainState` at P and above.
- **Repro** on a reflink copy of mxrp p2 m6, as a keyless follower with no peers:
  - pin 104df49c: 438 of 438 evidence items wrong;
  - fixed binary: the start repair ran once, and 438 of 438 equal gov5's values;
  - a fresh CP1 init from B2 with the fixed init writes the checkpoints, so the start repair is not needed.

## Follow-up

- Operators of existing CP1 datadirs need nothing: the start repair covers them.
- `eth_getProof` at a number is unchanged (it is refused, as before).
