# devlog-257: the catch-up importer runs the Profile-1 deferred check for the live block (VIEW 816)

Date: 2026-12-08. Branch `fix/p1-catchup-live-deferred-check`, base main 104df49c (the chain-94 pin).

## Finding (mx7702b, chain 4351, VIEW 816)

- m1 (leader of 808-815) was SIGKILLed right after it broadcast the PrepareQC for 811 on block 706. Every node timed out 811, and m2 led 816 with block 707 (0xa1d86ac7…), parent 706.
- On m3 (n42-26), 706 had been staged at 811 as authenticated Gov5 reverse ancestry beside its normal follower import. When 707 arrived, the orchestrator released the buffer ("releasing reverse-delivered authenticated Gov5 ancestry in execution order blocks=2"). So 707 went through `import_h2_v4_catchup_block`, not the follower eager import.
- The catch-up importer sends `BlockImportedWithParent` and re-runs the checks of children waiting on the block. It never ran the deferred check of the block itself. The Profile-1 Round-1 vote needs both pieces of evidence (`round1_vote_evidence` = imported AND `checked_parents`), so m3 held its vote until the 12 s timer fired.
- With m1 down, 816 had no quorum: TC(816), then VIEW 824. The cost was one view, liveness only. It failed closed: no vote was signed without the check.

## Fix

- `import_h2_v4_catchup_block` calls the new `spawn_catchup_deferred_check` for a block that no CommitQC names (`!commit_covered`) whose view is at or above the engine's current view. The check runs beside `new_payload`, as on the follower path.
- The report goes through `deferred_check_rx` with `reruns: 0`. Retry, re-run caps and stale-report handling therefore are the existing `handle_deferred_check_report` logic.
- The check is skipped when:
  - the node is not Profile 1;
  - the node is halted;
  - the EL does not run deferred checks;
  - the block's verdict is already filed (ledger `decided`).
- Commit-covered and older-view blocks are never voted on, so they are not checked. This avoids a check per block during a long catch-up.
- New metric: `n42_deferred_check_catchup_total`. Log line: "deferred check finished (catch-up import)".

## Alternatives considered

- **Keep the live proposal block out of the ancestry release and route it through the follower import.** The release keeps the strict parent-before-child order on purpose (Syncing poison), and splitting the segment there touches more of the catch-up logic.
- **Hand the check over from the release to the follower path.** That path never sees the block in this case.

## Test

- `orchestrator::tests::profile1::view816_catchup_import_runs_the_deferred_check_for_the_live_block`:
  - a commit-covered catch-up block is not checked;
  - the live, uncovered block is checked and reports `Checked` with the right parent;
  - a second delivery after the verdict is not checked again.
- Without the fix, the test fails (no report within 5 s). With it, the whole `n42-consensus-service` test suite passes (544 lib tests plus the integration tests), and clippy `-D warnings` is clean.

## Follow-ups

- Not in this PR (normal development):
  - receipts `logs: null` in `Gov5RpcCompatLayer`;
  - IPC through the middleware (#145);
  - arming base_eff on restart (decided with the AM42 transport work).

## 2026-12-22: the first block after a snapshot start

- After a start from a CP1 bundle the head is the pivot. The anchor above it is executed but has no CommitQC before the first commit, so the first block can come as the child of a block above the head. The catch-up importer runs the check for it (above), and a child of a block executed above the head goes through the follower import (`executed_above_head`). No node code changed.
- New tests, `orchestrator::tests::first_block_vote`: from the anchor QC, the Gov5 bodies and the signed proposal to the published vote.
  - Both blocks released as ancestry: one check for the proposed block, one vote. With the call of `spawn_catchup_deferred_check` removed the test fails with no vote.
  - The anchor already executed by the follower import: one vote.
  - The check refuses the block, or cannot decide: no vote.
