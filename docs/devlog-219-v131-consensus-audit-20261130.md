# devlog-219: v1.3.1 consensus re-audit (N1–N7, rs self-checks, Profile-1 switches)

Date: 2026-11-30. Branch `fix/v131-consensus`, on main b549b3f. One commit per item.

## Background

n42-58's v1.3.1 re-audit raised:
- items N1–N7;
- two self-checks first found in n42-rs:
  - can a late PrepareQC or proposal overwrite TimedOut, so that `c` counts a view twice?
  - is the leader's own CommitVote gated on durability?
- the Profile-1 environment switches that skip re-execution or the sync anchor (AM44 item 5).

Each item was confirmed or refuted against the code. The confirmed ones are fixed. The wire format is unchanged.

## Verdicts and changes

| Item | Verdict | Commit | Change |
|------|---------|--------|--------|
| N2 | confirmed | 321221a | `N42_SHARED_EXECUTION` added to `PROFILE1_FORBIDDEN_ENV` |
| AM44 item 5 | no other gap | 5101cb6 | test pinning the switch list |
| N4 | confirmed | 6a2e70f | `deferred_vote_is_safe()` re-checks the lock when a deferred vote is released |
| N5 | confirmed | 2105231 | a NewView is withheld until its view is persisted |
| N6 | confirmed | 2770040 | a repeated proposal keeps the first justify for the pending vote |
| AM33 `c` counted twice | confirmed | 79873ba | `enter_voting` and `enter_pre_commit` keep `Phase::TimedOut` |
| N3/N7 | confirmed | 9a552b6 | late and mis-signed messages give their verified QC to the lock |
| N1 | confirmed and reproduced | 2bd8e85 | engine-verified bindings only; catch-up head only under a CommitQC |
| leader CommitVote durability | refuted | — | `cast_leader_commit_self_vote` (voting.rs ~230-250) runs `persist_before_commit_vote` and holds the vote |

### N1 (bindings and the catch-up head)

What went wrong:
- `process_message_inner` returns Ok for a stale message without verifying it (state_machine.rs, stale branch).
- The orchestrator then bound every hash the message named: a proposal's own block, its QCs, a Timeout's high QC and a TC's high QC.
- The reverse walk fetched that block and executed it. `import_h2_v4_catchup_block` then sent an FCU with head = safe = that block and raised `execution_validated_head_view`.

Reproduction on main: a forged stale Timeout (H2-v4, QC signed in the native domain) made the named block reth's FCU head, at height 101 and floor view 1.

The fix has two parts:
- (a) The engine records `(block, view)` only where it verified something:
  - the proposer signature on a safe proposal;
  - any QC whose aggregate signature verified: justify, piggybacked or standalone PrepareQC, CommitQC, Timeout or TC high QC, the QC jump, late adoption.

  The orchestrator drains `take_verified_block_bindings()` after each message. A verified entry is bound even if the message is refused later.
- (b) In a released reverse-walk segment, only blocks at or below the highest block with a verified CommitQC move head, safe and the floor. `h2_v4_known_committed` checks four places:
  - the engine's committed QC;
  - `async_commit_states`;
  - `committed_blocks`;
  - `h2_v4_catchup_finalized`.

  Blocks above it are executed and recorded as side blocks (`replayed_side_blocks`, eager-validated), the same way an AM35 journal replay keeps uncommitted blocks. Their commit later finds them execution-ready.

Alternatives considered:
- Verify the stale message in the orchestrator. Rejected: it would duplicate the engine's domain and validator-set resolution.
- Drop catch-up of uncommitted blocks altogether. Rejected: the child of a certified block would then wait for a refetch after the commit.

### N3/N7

`adopt_late_qcs` runs on the stale branch. It adopts these QCs:
- a late Timeout's high QC;
- a late PrepareQC, prepare domain only;
- a late Proposal's justify and its piggybacked PrepareQC.

A Timeout whose sender signature fails still gives its high QC.

`adopt_qc_if_higher` verifies only a QC that is above the lock and at or below the current view, because a lock above the view cannot be snapshotted.

The i6 refusal is unchanged: it happens at vote time in `profile1_vote_allowed`.

### N4

The first version applied only `justify.view >= lock.view`, and the gov5 vector `v6_round2_gate` failed. In that vector the block's own PrepareQC arrives before its import and locks on the very block being voted on.

The rule now also accepts a lock on the proposal's own block or on its justify block. Both mean the proposal extends the lock.

### N5

`advance_with_tc` emits the NewView before the ViewChanged persist. In the orchestrator, `handle_engine_output` now calls `withhold_unpersisted_new_view` before it broadcasts:
- it persists the view first;
- if the persist fails, it withholds the NewView and counts `n42_unpersisted_new_view_withheld_total`;
- a node without a state file is unchanged.

### AM44 item 5: Profile-1 switches

Refused on Profile 1:
- `N42_SKIP_STATE_ROOT`, `N42_DEFER_STATE_ROOT`, `N42_SKIP_TX_VERIFY`;
- `N42_COLOCATED_VOTE`, `N42_SHARED_EXECUTION` (new);
- `N42_QMDB_ADOPT_BUILT`, `N42_LEADER_INSERT_EXECUTED`;
- `N42_SYNC_ANCHOR` (Enforce is forced);
- every `N42_GOV5_*` (state-root trust, QMDB execution, bootstrap bundle, genesis bootstrap, replay import).

Not refused, with the reason:
- `N42_COMPACT_BLOCK`: no effect on Profile 1. The QMDB store is always authoritative there, so `with_peer_outputs(false)` applies, and payload outputs need shared execution.
- `N42_QMDB_BOOTSTRAP` and `N42_FINALIZED_RANGE_BOOTSTRAP`: read only in observer mode.
- `N42_BUILD_ON_SEAL` and `N42_BUILD_ON_OUTPUT`: builder side only, on the leader's own block. Reviewed by the coordinator: allowed on Profile 1.

## Tests

| Area | Tests |
|------|-------|
| chainspec | `shared_execution_is_forbidden`, `switches_that_skip_execution_or_the_sync_anchor_are_forbidden` |
| engine, N4 | `n4_a_deferred_vote_is_withheld_once_the_lock_rises_above_its_justify`, `n4_a_lock_on_the_proposed_block_itself_keeps_the_deferred_vote` |
| engine, N6 and AM33 | `n6_a_repeated_proposal_keeps_the_first_justify_for_the_pending_vote`, `am33_a_late_proposal_after_a_timeout_does_not_count_the_view_twice` |
| engine, N3/N7 | `n3_a_late_timeout_high_qc_is_adopted`, `n7_a_late_proposal_justify_and_a_late_prepare_qc_are_adopted`, `n7_a_timeout_with_a_bad_sender_signature_still_gives_its_high_qc`, `n7_a_qc_above_the_view_is_not_adopted_by_the_late_path` |
| engine, N1 | `n1_a_stale_message_reports_no_binding_it_did_not_verify`, `n1_a_verified_timeout_qc_is_reported_as_a_binding` |
| orchestrator | `n1_a_stale_message_with_a_forged_qc_binds_no_block`, `n1b_catchup_without_a_commit_qc_moves_neither_head_nor_floor`, `n1b_a_released_segment_moves_the_head_only_through_its_committed_block`, `n5_a_new_view_is_withheld_until_its_view_is_persisted` |

Checks against the unfixed code:
- These tests fail without their fix: N3, N4, N5, N6, AM33, the N7 late-proposal test, and the orchestrator N1 test (which fails on main).
- The range and reverse-walk fixtures now record a CommitQC for their top block. Without it, 11 of those tests saw the tail held as side blocks, as N1(b) intends.

Every commit passes, for n42-consensus and n42-consensus-service (and n42-chainspec where touched):
- `cargo test`;
- `cargo clippy --all-targets -D warnings`;
- rustfmt on touched lines only.

## Open items

- Observe-mode range import on non-P1 chains still sends an FCU for blocks under a loose anchor. It is not a security boundary, and Profile 1 enforces anchors.

## Local kill tests (AM37 set)

Binary `n42-node-v131-1e35881` (sha256 7dfb6dc4…c714), the branch merged with main 546e08e. CPUs 64-98,100-127. Log: `/data/n42-build/am35e2e-f2-n42-26/v131.log`.

| Case | Result |
|------|--------|
| arm15 (15 kill/restart cases) | 15/15 pass |
| catch-up | 3/3 pass |
| catch-up across epochs | 3/3 pass, 24 epoch transitions |
| am37 laggard | pass, head in 3.55 s, 0 refused, 0 mismatches at height 202 |
| am37 laggard across epochs | pass, the same, 2 epoch transitions on the laggard |
| jdel | pass, 0 votes at or below the floor, 0 errors, all 217088 tx hashes on all members |
| F8 | 5/5 pass |

No panic and no `inconsistent` line in any member log.

The first start was void. The harness genesis had no AM39 extraData, so every node refused it at startup. The harness now writes the configDigest printed by `n42-node init` into extraData. This was a harness gap, not a node fault.

## Mixed round mxv131

Five members, chain 4242, Profile 1. n42-26 ran members 3 and 4 on `n42-node-v131-1e35881`. T0 was 11:50 EST.

The coordinator reported:
- hashes 0..634 equal on all five members;
- tx hashes 155848/155848;
- miner == leader;
- 0 receipts missing;
- 0 leader-match refusals on the n42-26 members;
- the n42-26 join (J) within bound, with a 29 s gap.

The n42-26 kill steps:

| Step | What | Result |
|------|------|--------|
| K3 | SIGKILL v3, restart 10 s later | recovered consensus view 487 (≥ the entered 487), head guard snapshot-exact at 485 |
| W | SIGTERM v3+v4 at T0+79m | both exited rc=0 within 64 ms, no forced SIGKILL; restart OK at block 537 |
| B | SIGKILL v3+v4 at T0+87m | restart OK at block 590, then 60 more commits on each |

Across v3/v4 there were 0 lines of panic, `inconsistent` or `twig metadata`.

One anomaly, which predates this branch:
- At each of the W and B restarts, v4 logged `ERROR journalled block not replayed` for two orphans. One was #64, v4's own leader block from view 69; the other was #193. Neither is on the canonical chain.
- Their parent was persisted, so replay called `new_payload`. That failed because no QMDB branch state exists for a non-tip parent.
- Consensus and state were unaffected.
- `journal_replay.rs` is not changed by v1.3.1.
- Follow-up: drop journalled non-canonical records at or below the committed height without an ERROR.
