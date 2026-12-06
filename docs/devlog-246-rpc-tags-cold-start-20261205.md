# devlog-246: eth RPC safe/finalized after a cold start (PR-A) (2026-12-05)

Numbered 246, not 245: a parallel branch (PR-B, the leader build path) may
take 245.

Rule (coordinator ruling): eth `latest` = the committed head; `safe` and
`finalized` are always answered (never null after a CP1 bundle start or a
genesis start) and never move backwards. After a bundle start at pivot P,
safe = finalized = P until the chain passes P+1.

## Problem

reth's eth `safe`/`finalized` are its in-memory tags, loaded at boot from the
`ChainState` table and changed only by an FCU with a non-zero hash (zero =
keep). N42 sends E14 tags (`fcu_tags.rs`: safe = committed head's parent,
finalized = the persisted block at or below safe on its chain, else zero).

- CP1 `cp1_init` wrote no `ChainState` entries, and there is no FCU at start
  when the block journal is empty: both tags were null (`eth_getBlockByNumber`
  returned null, state calls -32001) until the first commit's FCU.
- The persisted source was reth's in-memory persisted marker, empty until
  reth's first write in the run: finalized stayed zero for about two commits,
  and forever on a node that never commits.
- Nothing kept a tag from stepping back (E14 for head P names P-1, below the
  pivot the bundle certifies).

## Changes

- D3a `bin/n42-node/src/init_snapshot_main.rs` (`cp1_init`): before the
  provider commit, `save_safe_block_number(P)` and
  `save_finalized_block_number(P)`. Both keys are written on purpose: reth's
  `last_finalized_block_number` reads the first `ChainState` entry, so a
  safe-only write would read back as finalized. `BlockchainProvider::with_latest`
  loads both at boot, before any FCU.
- D3b `fcu_tags.rs` `ForkchoiceTags::with_database_tip`: when the persisted
  marker is empty, the persisted block is reth's database tip
  (`last_block_number` + `block_hash` on a read-only DB provider; wired in
  `bin/n42-node/src/main.rs` `profile1_fcu_tags`).
- D4 `fcu_tags.rs`: `HighWaterMarks` (two `AtomicU64`, shared by all clones);
  `with_floor(safe, finalized)` seeds them from reth's stored tags at start
  (`canonical_in_memory_state().get_safe/finalized_num_hash()` in
  `profile1_fcu_tags`: P after a bundle start, the last run's tags after a
  restart). A computed tag below its mark is sent as zero; a tag equal to it
  is sent again (an FCU that failed is simply retried). `deferred_tags` keeps
  its hash API; the numbered form `deferred_tag_blocks` feeds the marks.
- D3c `orchestrator/mod.rs` `announce_startup_forkchoice_tags`, called in
  `run()` after the AM35 journal replay and before the startup schedule (not
  when halted): one FCU `fcu_state(head, head)` for the restored head.
  Safety: the head is reth's own head at start (or the block the journal
  replay just made canonical), so no block becomes canonical through it; it
  is used only when no block is committed yet (genesis/bundle start) or the
  head is the committed block or an ancestor of it by known links
  (`ForkchoiceTags::descends_from`); otherwise it is skipped. An update whose
  tags are both zero (bundle start at head P: E14 gives P-1 < P) is not sent.
  `execution_bridge.rs` is untouched (PR-B).

## Bundle-start sequence

| moment | reth safe / finalized | why |
| --- | --- | --- |
| boot after `cp1_init` | P / P | ChainState written by the init |
| startup FCU, head P | not sent | E14 gives P-1 for both, below the marks |
| commit P+1 | P / P | safe = parent; finalized = DB tip P |
| commit P+2, before reth's first write | P+1 / P | finalized from the DB tip |
| later | E14 | persisted marker |

Genesis start: head = safe = finalized = genesis (startup FCU sends it).

## Tests

- `init_snapshot_tests::cp1_init_writes_a_datadir_the_node_starts_from`:
  `last_safe_block_number` = `last_finalized_block_number` = P, and a
  `BlockchainProvider` built on the datadir has in-memory safe = finalized =
  (P, hash P) before any FCU (what eth RPC answers at boot).
- `fcu_tags` unit tests: `an_empty_persisted_marker_falls_back_to_the_database_tip`,
  `a_persisted_block_stepping_backward_never_moves_finalized_back`,
  `a_bundle_start_holds_both_tags_at_the_pivot`, `a_genesis_start_names_genesis`,
  `descent_by_known_links`.
- Orchestrator (mock EL): `e14_a_bundle_start_never_sends_tags_below_the_pivot`
  (no startup FCU at head P; the first commit FCU is (P+1, P, P); no FCU names
  a tag below P), `e14_the_startup_forkchoice_names_the_restored_head`,
  `e14_the_startup_forkchoice_on_a_genesis_start` (and none off Profile 1).

## Limits

- Not tested on a live node: the eth RPC answer itself, reth's FCU handling
  of the startup update, and the `database_tip` closure against a running
  reth (covered only by type checks and the provider-level init test).
- The observer path gets the DB-tip fallback and the marks but no startup
  FCU; it relies on reth's stored tags until it follows a commit.
- If the consensus snapshot is lost (no committed QC) while reth's head is an
  uncommitted block a leader build made canonical, the startup FCU tags that
  head (as the existing build path already did); the marks still keep the tags
  from moving back. PR-B addresses the build path.

## Status / next

Done: D3a, D3b, D3c, D4 with tests. Next: PR-B (leader build FCU) and a live
bundle-start check of `eth_getBlockByNumber("safe"/"finalized")`.
