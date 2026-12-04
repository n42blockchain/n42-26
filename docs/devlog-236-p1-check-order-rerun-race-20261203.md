# devlog-236: P1 check order (authority recovery last) and the deferred re-run cap race (2026-12-03)

Branch `fix/p1-check-order-rerun-cap` from `origin/main` (87fd4a3). Two low-priority follow-ups
from the coordinator's review of #99 (devlog-227) and #103 (devlog-228).

## 1. Cheap checks before EIP-7702 authority recovery

### Problem

`plan_tx` (`n42-consensus-service` `deferred_check.rs`) recovered every EIP-7702 authority
(one secp256k1 ecrecover per tuple) when it built a transaction's `PlanTx`. The vote path
(`n42-node` `el/deferred.rs` `check_inner`) builds every `PlanTx` before `deferred_tx_plan`
runs, so a block refused by a cheap stateless stage (stage 0 `tx_type`/`chain_id`, stage 1
fee caps, initcode, nonce, intrinsic/floor gas, stage 2 `block_gas`) still cost one ecrecover
per authorization in the block. The builder (`native_payload.rs`) builds the same `PlanTx` per
pool candidate, so a candidate its filter refuses on gas or fees also paid for its tuples.

### Design

- `PlanTx::authorities` is now an `Authorities` enum: `Recovered(Vec<Address>)` (tests,
  hand-built plans; `From<Vec<Address>>`) or `Signed(Vec<SignedAuthorization>)`. `plan_tx`
  stores the signed tuples and recovers nothing. `Authorities::iter` recovers lazily, in tuple
  order, skipping a tuple that does not recover (the same `recover_authority`, coordinator's
  F3 bounds).
- `deferred_tx_plan` stage 3 is the only reader: per transaction in index order, it walks the
  lazy iterator and stops at the first authority that is a sender of the block. Stages 4 and 5
  never read authorities.
- `IncludabilityFilter::admit` collects the authorities after `check_envelope`, `check_alone`
  and the block-gas check, i.e. at the point of its `authority_is_sender` check, and keeps the
  collected list in `Admitted` (one recovery per admitted transaction, as before).

### Why the reported id cannot change

The draft order (section 3.3) is total: stage 0 (all indices), stage 1 (all indices), stage 2,
stage 3, stages 4 and 5. Authority recovery feeds stage 3 only. Moving it from before stage 0
to inside stage 3 changes no input of stages 0 to 2, so the first failing id among them is the
same; when they all pass, stage 3 sees the same senders set and, transaction by transaction,
the same authorities in the same tuple order, so its first hit (index and authority, hence the
message text) is the same as `find` over the eagerly recovered list. Recovery is pure (no
error path, a failed tuple is skipped exactly as `filter_map` skipped it). The builder's check
order is unchanged; only the recovery moved to the check that reads it.

Sender (signature) recovery is not moved: `signature` is a stage-0 id and precedes every
stage-1 id at every index, so a later transaction's cheap stage-1 failure cannot be reported
without knowing that no earlier or later transaction fails `signature`. It still runs after the
envelope checks (`envelope_refused` skips recovery for a refused type or chain id), as before.

### Proof

- Unit test `deferred_check::tests::cheap_refusals_recover_no_authority` with a thread-local
  `recover_authority` counter (cfg(test) only): real signed tuples (secp256k1); `plan_tx` on a
  decoded type-4 envelope recovers 0; blocks refused by `fee_cap_below_base_fee` (index 1),
  `signature` (index 1) and `block_gas` recover 0; `authority_is_sender` on the second tuple
  recovers 2 (the third is never recovered); a passing block recovers 3; the builder's filter
  recovers 0 for a candidate refused on `block_gas` and 3 for an admitted one. Every verdict is
  compared with the same block's verdict with all authorities recovered up front (equal id,
  index and text).
- r5 vectors (PR #108, `origin/test/p1-vectors-r4`, not on this branch): in a throwaway
  worktree, that branch merged with this one, `r5_every_vector_by_outcome_and_check_set`
  (n42-consensus-service) reports 171 of 171 and `r5_vectors_through_the_vote_path` (n42-node)
  passes with 168 of 171 plus its three ruled `rewards_body`/`rewards_root` vectors, exactly as
  on the r5 branch alone. A temporary per-vector dump of the reported id in both runners,
  before and after, is identical for all 171 vectors.

## 2. The immediate re-run cap race (#99)

### The race

The re-run cap (3) was carried by each report (`DeferredCheckDone::reruns`), so it bounded a
chain of reports, not a block. Nothing tracked a block's runs across chains, and a block can be
checked more than once: the eager-import task runs the first check each time block data for
the hash is handled, and `handle_block_data` drops a duplicate only while the hash is still in
`pending_block_data` (it leaves on commit, eviction and the sync clear), and a first run that
read the registry before the parent's result was filed can report after a later run. The
immediate path (`Retry` whose parent is already in `deferred_check_inputs`) spawned a re-run
without asking whether one was already running.

Sequence (the test reproduces it deterministically):

1. Parent P's import completes: `rerun_deferred_checks_after(P)`; P is in the inputs.
2. First run A of block H reports `Retry` (reruns 0): P is in the inputs, re-run A1 starts.
3. A second first run B of H reports `Retry` (reruns 0) while A1 runs: P is in the inputs,
   re-run B1 starts. Two re-runs of H run concurrently.
4. A1 and B1 answer `Retry` (reruns 1) and re-run again at once, twice more each: six re-runs
   of H, double the cap. Each further first run adds three more.

Two smaller shapes of the same defect: a kept `Retry` was replaced by a newer report of the
same hash with its lower count (`retain` then `push_back`), which restarted the cap; and a
`Retry` that landed after H's definite verdict (Checked or Refused, from another run) was kept
or re-run, re-running a decided block and, in the FIFO, taking one of the 32 slots that a
waiting block needs (an evicted entry gets no Round-1 vote here).

### Fix

`ConsensusService::deferred_check_ledger`: per block hash (bounded, 256, oldest forgotten
first) a `DeferredCheckLedger { reruns, rerun_in_flight, decided }`.

- The cap reads the block's `reruns` (merged as the max with a report's own count, so an
  explicit count still binds). `spawn_deferred_check_rerun` increments it and sets
  `rerun_in_flight` only when it actually spawns; the report's count is the ledger's.
- A report from a re-run (`reruns > 0`) clears `rerun_in_flight`. A `Retry` while a re-run is
  in flight is left to that re-run (it started after the parent's import, so it is at least as
  fresh). A definite verdict sets `decided` and drops any kept entry; a later `Retry` is stale
  and dropped.
- `rerun_deferred_checks_after` checks the ledger again before spawning a kept entry.
- `RetriedDeferredCheck` no longer carries a count.

Nothing changes for the engine: every report still reaches `handle_deferred_check_done`; a
`Retry` never produced an engine event. A first run's definite verdict (e.g. a block re-proposed
after its refusal left the engine's FIFO) still reaches the engine as before; only re-runs are
gated by the ledger. A re-run whose report never comes (channel closed at shutdown) leaves
`rerun_in_flight` set: no further re-run of that block, the safe side (no vote; the view times
out as with any missing vote).

### Test

`orchestrator::tests::profile1::gap1_the_rerun_cap_holds_per_block_across_concurrent_reports`
(scripted EL that always answers `Retry`): two first-run reports of one block after its parent's
import give exactly 3 re-runs (6 before the fix: `left: 6, right: 3`); a further report after
the cap starts none; a kept `Retry` at count 2 followed by a report at count 0 re-runs once
when the parent imports; a `Retry` after `Checked` is neither kept nor run. The #99 test
`gap1_a_retried_check_runs_again_once_its_parent_imports` passes unchanged.

## Status

- [x] Authority recovery deferred to stage 3 (vote path and builder); ids unchanged, r5 171/171.
- [x] Counter test: cheap refusals recover no authority.
- [x] Per-block re-run ledger; deterministic race test fails before, passes after.
- [x] clippy `-D warnings`; n42-consensus, n42-consensus-service, n42-node tests.

## Next

- If the sender ecrecover ever matters for refused blocks: the only legal saving is to stop at
  the first stage-0 failure in index order after all envelope checks, which the parallel
  recovery already nearly does; not pursued.
