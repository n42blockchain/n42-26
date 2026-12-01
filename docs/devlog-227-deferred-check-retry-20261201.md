# devlog-227: Profile-1 Round-1 vote waits for the deferred check's verdict (Gap 1)

Date: 2026-12-01. Branch `fix/deferred-check-retry` from `origin/main`.

## Problem (Gap 1)

On Profile 1 the Round-1 vote is execution-gated. Before this change the
engine released it on the node's own import of the block
(`on_block_imported`) as long as the block was not in `refused_blocks`. The
deferred proposal check (`DeferredChecker`, gov5 `deferredTxPlan`) answers
`Retry` while the parent's result is not filed or its post-state is not open,
and the orchestrator dropped a `Retry`. A block the check would refuse once
decidable, e.g. three 170M-gas-limit transfers whose Σ gasLimit exceeds the
block limit (devlog-226, `profile1_sum_gas_limit.rs`), imports fine
(gasUsed 63,000) and so received this node's vote.

## Design decisions

1. **The vote needs "Checked" AND the import (backstop).** A new engine
   flag `round1_check_required` (default off) changes the Round-1 vote
   evidence on Profile 1. The vote needs both this node's import of the block
   (`new_payload` Valid, reported with its parent) and the check's definite
   "Checked" verdict (`checked_parents`). Neither alone is enough. One helper,
   `round1_vote_evidence` (`protocol/proposal.rs`), is read by every Round-1
   vote site: the proposal handler, the import gate and the rejoin
   standing-proposal vote. The refusal check is unchanged and still comes
   first. The Phase-B "checked vote before the import" path is removed:
   `on_block_checked` only records the verdict and sends no vote of its own.
   The vote goes out through the import gate (`release_import_gated_vote`,
   factored out of `on_block_imported`). `on_block_checked` also calls that
   same gate, because in the import-then-Checked order the import has already
   passed and nothing else would release the vote. Both orders vote exactly
   once.
2. **Unsupported keeps today's rule.** The flag is set by
   `ConsensusService::with_profile1_gate` from a new
   `ExecutionLayer::runs_deferred_check()` (default `false`;
   `RethExecutionLayer` returns `self.deferred.is_some()`). An execution
   layer whose check answers `Unsupported` (delegated, RPC, mocks) leaves the
   import releasing the vote. Off Profile 1 the flag has no effect
   (`round1_needs_execution()` is false), and native and gov5-only behaviour
   is untouched.
3. **Retry is run again when its input arrives (orchestrator).** The checked
   payload now travels back with the outcome (`DeferredCheckDone` struct). On
   `Retry` the orchestrator keeps `(hash, parent, payload, reruns)` in a
   bounded FIFO (32). `rerun_deferred_checks_after(imported)` runs at each
   point where an import completes and the engine gets
   `BlockImportedWithParent`: the eager import (`finish_eager_import_completion`),
   the sync import and its retry (`execution_bridge.rs`), and the authenticated
   catch-up (`finish_h2_v4_catchup_block`). The node files the follower's
   result for the block (`qmdb_state_root.rs`, `remember_executed_fields`)
   inside reth's `new_payload` before it returns Valid, so by then the
   child's missing inputs (parent result, parent post-state) are present.
   Every kept check whose parent is that block is spawned again through
   `el.deferred_check`; the outcome comes back on the same channel.
   A Retry that lands after its parent's import already completed is matched
   against the last 64 completed imports and run again at once. Re-runs are
   capped at 3 per check, so a transient error cannot loop.
   - Alternative considered: re-running from inside the engine. Rejected
     because the engine is a deterministic, event-driven state machine with
     no access to payloads or the EL. Another alternative was to poll the
     registry on a timer, rejected because it adds timing to a path that
     already has an exact event.
   - Not re-run on the block's own import: `DeferredChecker` returns Checked
     for a block whose own result is filed (executed-block shortcut, mirrors
     gov5 skipping the check for an applied block). A re-run triggered by the
     block's own import would turn every Retry into Checked, which reopens
     Gap 1.
4. **No deadlock.** A check that never becomes decidable leaves the block
   without this node's Round-1 vote. That happens when the parent never
   imports here, the re-runs run out or the entry is evicted. Nothing holds
   the round: the view timer is untouched and the view times out as with
   any missing vote. This is stated in comments at `round1_vote_evidence`
   and `handle_deferred_check_report`.
5. **Gap 2 (held commit vote) unchanged.**

## Answers to review questions

- After a refused hash is evicted from the 64-entry `refused_blocks` FIFO and
  the block is re-proposed, the check runs again only if block data arrives
  again *and* is not a duplicate. `handle_block_data` drops a hash still in
  `pending_block_data` (`N42_DUP_HASH_DROP`) before the eager-import task is
  spawned. Once the data is spawned, the check runs before the
  `bad_blocks.should_skip` / `block_guard.already_validated` skips inside the
  task, so it runs even for a block already validated or imported here. If
  the block's own result is filed, the executed-block shortcut returns
  Checked. A re-proposal without fresh block data runs no check; with the
  flag on, such a proposal gets no vote (no verdict), which is the safe side.
- Residual race: the first check is spawned beside the import. If the
  block's own import finishes first and files its own result, a check (or
  re-run) that reads the registry afterwards takes the executed-block
  shortcut and returns Checked. That shortcut lives in `n42-node`
  `el/deferred.rs` and was not changed here.

## Tests

- n42-consensus (engine), `gap1_*` in `protocol/state_machine.rs`:
  import then Checked → exactly one vote; Checked then import → Checked
  alone no vote, then exactly one vote; Checked before the proposal → no
  vote until the import; imported and Checked before the proposal → the
  proposal votes; Retry then re-run Checked → vote; import then Refused → no
  vote (a late Checked does not vote either); import without a verdict → no
  vote, proposal stays pending; flag off → import votes; flag inert off
  Profile 1.
- n42-consensus-service (orchestrator), `orchestrator/tests/profile1.rs`:
  `gap1_a_retried_check_runs_again_once_its_parent_imports` (a Retry is
  kept, an unrelated import does not re-run it, the parent's import does,
  and the new verdict comes back. A Retry after its parent's import re-runs
  at once. The re-run cap holds.)
  `gap1_the_verdict_wait_follows_the_execution_layer` (no EL / Unsupported
  EL → flag off; an EL that runs the check → flag on; no Profile 1 → no
  Retry kept).
- Mutations: (A) dropping the Checked requirement (`return imported`, the
  old refused-only gate) fails 4 engine tests. (B) dropping the imported
  requirement (`return checked`, the old Phase-B release) fails 2 engine
  tests. (2) disabling the parent match in
  `rerun_deferred_checks_after` fails the orchestrator re-run test.

## Status

- [x] Engine gate: Checked AND imported at every Round-1 vote site (P1 with the check only).
- [x] Phase-B checked-before-import vote removed.
- [x] Orchestrator Retry re-run on parent import, bounded.
- [x] Engine and orchestrator tests, two mutations.
- [ ] Gap 2 (held commit vote): out of scope by ruling.

## Next

- Decide whether the executed-block shortcut in `DeferredChecker` should
  still apply on the vote path (it can turn a Retry into Checked once the
  block's own import files its result).
- Multi-node run on Profile 1 with Σ-gasLimit-overflow proposals.

## Coordinator ruling (2026-12-01)

The coordinator ruled that the backstop is adopted for Profile 1. A Round-1
vote is sent only when the deferred check returned Checked AND this node's
own import of the block is Valid. The Phase-B vote on the check alone (gov5
votes on the check, before its import) is dropped on n42-26. The vote's
bytes do not change (`phase_b_round1_on_the_check_and_the_execution` still
matches gov5's `prepare_vote_v2`), but it is now cast later, once the
execution completes. Gap 2 (the held commit vote) stays as it is. Non-P1
behaviour is unchanged: off Profile 1, `round1_vote_evidence` is the import
alone, as before.

Changed existing tests (`crates/n42-consensus-service/tests/profile1_v6.rs`):

- `phase_b_round1_on_the_check_commit_vote_on_the_execution` became
  `phase_b_round1_on_the_check_and_the_execution`: Checked alone casts no
  Round 1; the import then casts it, byte for byte.
- `phase_b_extends_rule_and_check_before_the_proposal`: a check before the
  proposal votes only once the import is in.

## The five unsound shapes vs the backstop

`crates/n42-node/tests/profile1_vote_backstop.rs` ports the harness of
`test/includability-soundness` (a78b215, base: the pin) onto main. For each
shape it runs the real `DeferredChecker::check` (Checked) and the stock
import (`BasicBlockExecutor` over `N42EvmConfig`: Err, i.e. not Valid). It
then feeds a Profile-1 `ConsensusEngine` with the check enabled: the
leader's proposal, `BlockChecked` from that verdict, and no
`BlockImportedWithParent`. No Round-1 vote is cast. Import errors on main:

| Shape | Import error |
|---|---|
| 1a credit to a fresh account at gas 21,000 | lack of funds (0) |
| type-4 payer halting on authorization gas | lack of funds (1) |
| payee delegated in-block to reverting code | invalid nonce: expected 1, got 0 |
| 2a authority that is also a sender | invalid nonce: expected 1, got 0 |
| B1 calldata below floor | gas limit below floor gas: required 655000, got 175000 |
| B2 gas 40M | intrinsic gas exceeds cap 16777216 |
| B2 gas 2^24 | gas limit below floor gas: required 28815000 |

A control block (Checked, import OK) gets exactly one vote on the same path.
Mutation B (drop the imported requirement) fails all five shape tests; the
control still passes.

Not covered: the orchestrator's mapping (a failed import never sends
`BlockImportedWithParent`). These tests apply that mapping by hand; the
orchestrator paths that send the event are reached only after
`new_payload` returns Valid (see the call sites listed above).

## Devnet latency under load (backstop cost)

The devnet: a fresh 4-validator Profile-1 chain made only of n42-26 nodes, built from 1c185a8. Its parameters were chain 42917, 1 s blocks, base timeout 4 s, leader tenure 1, deferred depth 1. Nodes ran on shared cores. The load came from `n42-stress`: about 1,196 transfers/s for 300 s, which gave 303 loaded blocks at a median of 1,200 tx per block (minimum 400, maximum 1,400). Timings were measured on follower votes only (n = 903), across views 37-337 on all four nodes.

| delay (ms) | p50 | p90 | p99 | max |
|---|---|---|---|---|
| Checked → Round-1 vote sent | 9.9 | 14.2 | 21.5 | 85.1 |
| proposal received → vote sent | 18.1 | 22.9 | 32.9 | 92.2 |
| vote sent → next view entered | 12.0 | 17.0 | 29.2 | 161.6 |
| view length | 1000.5 | 1009.5 | 1095.7 | 1173.9 |

- Under load, the import released all 903 votes. The check itself takes a median of 2.2 ms (maximum 8 ms), and the import lands about 10 ms after it. The backstop therefore adds about 10 ms (p50) to the Round-1 vote, which is about 1% of the 1 s view and about 2% of the base timeout at the worst case.
- Over 1,047 checks there were no Retry, re-run or Refused verdicts. Apart from the view-1 startup timeout, there were no view timeouts.
- A fresh P1 datadir abstains under AM43 until a vote floor is set, so the devnet ran with `N42_CONSENSUS_VOTE_FLOOR=1`.
- The scripts and logs are in `/data/n42-build/gap1-lat-devnet/` and are to be deleted afterwards.
