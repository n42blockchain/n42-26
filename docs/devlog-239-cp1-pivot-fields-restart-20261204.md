# devlog-239: CP1 pivot executed fields lost on restart, 2026-12-04

## Incident (mxcp1 v3, chain 94, Profile 1)

A node started from a CP1 checkpoint bundle (pivot P = 14,700,568,
`0xea93…2480`, imported by `n42-init-snapshot`) ran normally. On restart,
283 blocks after P, it refused:

```
refusing to start: the CP1 pivot 14700568 0xea93… has no executed fields in …/consensus/executed_fields.log
```

`executed_fields.log` on disk was intact: 283 records, the pivot was record 0,
its fields equal to what header P+1 carries (stateRoot `0xe3c1…d9fb` =
`cp1-anchor.json` `post_state_root`).

## Cause

- `ExecutedFieldsRegistry::open` (`crates/n42-consensus/src/executed_fields.rs`)
  loads every record through `insert_in_memory`, which keeps only the newest
  `KEEP` = 256 blocks in memory. With 283 records the first one, the pivot,
  is evicted while the log is loaded.
- The CP1 bootstrap (`bin/n42-node/src/main.rs`, `load_profile1_cp1_base`,
  then at :876) checked `n42_consensus::executed_fields(&anchor.pivot_hash)`,
  which reads the in-memory registry. So every restart more than 255 blocks
  after P was refused.
- Latent: `compact_if_due` rewrites the log to the newest `KEEP_DURABLE` =
  1024 records once it holds 4096 (COMPACT_AT). A node that ran about 4,000
  blocks past P had P dropped from the file too; no change in how the log
  was read would have found it then.

## Why the node needs P's fields

Header N carries N−1's execution result (A10/AM25). P is the CP1 QMDB
execution base: no block this node executes re-derives P's result. The init
filed it from header P+1 (verified under the anchor Commit QC). Readers:

- the import of P+1: `finish_deferred` (qmdb_state_root.rs) and the
  deferred vote check (`el/deferred.rs`) read `executed_fields(parent)`;
- a leader building P+1 (`profile1_parent_result`);
- the restart check of a head at P (`require_head_result`, main.rs observer
  and participant paths), and the halt verdict of a commit of P+1;
- QMDB WAL replay from the base does **not** read executed fields.

Once P+1 is imported and committed, nothing reads P's fields again unless the
node is put back at P (QMDB recovery moving the consensus head down, a
re-import of P+1). The check at start is the cheap guarantee that these paths
can never stall on a missing result, so it stays.

## Fix

1. **Pinning** (`executed_fields.rs`): the registry has a small `pinned` set,
   given when the log is opened (`ExecutedFieldsRegistry::open_pinned`,
   `install_executed_fields_log_pinned`) so it applies before any record is
   loaded. Pinned blocks are never put in the eviction queue and a compaction
   writes them first (from memory, where they always are once filed), then
   the newest `KEEP_DURABLE` unpinned records. Genesis is pinned on every
   open; a CP1 node also pins P. Bound: at most two extra entries.
2. **CP1 bootstrap** (`cp1_anchor::install_cp1_executed_fields`, called from
   `load_profile1_cp1_base`): installs the log with P pinned. If P is still
   missing (a log compacted by a node before this fix), P's fields are
   recovered from the source the init took them from: header P+1 in the
   node's native header store, named by `cp1-anchor.json`
   (`next_block_hash`, or the anchor block when it is P+1). The header must
   hash to that name (the store re-checks keccak), be number P+1 with parent
   hash(P), and carry `post_state_root`. Its fields are filed durably (and
   pinned) as P's. Without that header the start is refused as before.
3. `reset_executed_fields_registry_for_tests` (doc-hidden): drops the process
   registry, so a test can play a restart in one process without
   `install_executed_fields_log` carrying the earlier in-memory entries over
   (which would hide this bug).

The incident log opens with P found once pinned (checked against a copy of
the evidence log, not committed): no manual repair is needed for that node.

Unchanged: every execution-result check (`finish_deferred`, the deferred vote
check, `RestartError::HeadResultMissing`); fields are never taken from an
uncertified header. The recovery source is the same header P+1 the init
used, bound by the hash the init recorded.

## Alternatives considered

- **Relax the check to a head at P.** The bootstrap runs before reth's
  provider is open and does not know the head; P's fields are also needed if
  QMDB recovery moves the head back to P. Rejected; the check stays and
  pinning makes it unreachable for a log written by this code.
- **Make `KEEP` larger.** Only moves the cliff.
- **Read the pivot from the log file at start** (scan the file for P instead
  of memory). Fixes the 256 case, not compaction.
- **Recovery only.** Would read the native header store on every restart and
  depends on it holding P+1; pinning makes the normal path need nothing else.

## Who is affected

- **CP1-started Profile-1 nodes**: every restart more than 255 blocks after P
  was refused; fixed. Nodes whose log was already compacted (about 4,000
  blocks past P on the old code) start through the recovery from header P+1.
- **Genesis-started nodes**: unaffected in behaviour. Genesis was already
  re-seeded at every install (`install_executed_fields_log`); it is now also
  pinned, so it stays in memory (one extra entry) and survives compaction.
  Side effect: a restart no longer appends a duplicate genesis record once
  genesis has left the in-memory window (it did before, one record per
  restart).
- The init (`n42-init-snapshot`) is unchanged: it writes P as the log's
  first record.

## Tests

- `executed_fields::tests::a_pinned_pivot_is_found_after_more_than_keep_blocks`:
  P then 300 blocks; reopened pinned, P is found; plain `open` evicts it.
- `executed_fields::tests::compaction_keeps_the_pinned_pivot_on_disk_and_in_memory`:
  genesis, P, then 4,196 and later 12,288 inserts; after each compaction the
  file holds P and genesis once each, the memory holds both, reopen finds P.
- `executed_fields::tests::genesis_is_pinned_and_not_refiled_on_restart`.
- `init_snapshot_tests::a_cp1_restart_finds_the_pivot_fields_after_pruning`
  (node level, real CP1 init on the fixture bundle): restart after 300
  blocks; restart after a compaction; a log compacted by an unpinned
  registry is refused without header P+1 and repaired once the native
  header store holds it.

On origin/main (with the new API names shimmed to the old behaviour and
main.rs:869-883 extracted unchanged) all four fail; the node-level test fails
with the incident message (`a restart 300 blocks after P: refusing to start:
the CP1 pivot 3 … has no executed fields`). With the fix: n42-consensus all
tests pass (388 lib + integration), n42-node-bin bin tests pass,
n42-node `qmdb_state_root`, `profile1_deferred`, `profile1_import` pass,
`cargo clippy --all-targets -- -D warnings` clean.

## Status / next

- [x] pin, compaction, CP1 recovery, tests, devlog
- [ ] restart the mxcp1 node on the fixed binary (no log repair needed)
