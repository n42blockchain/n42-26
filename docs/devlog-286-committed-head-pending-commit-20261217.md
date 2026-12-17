# devlog-286: an undecidable commit is held pending, not taken as C (2026-12-17)

## Why
In rehearsal B (12-17), m5 was upgraded from the pin to main ed33797d. Its first commit QC after the restart (view 14,744,235) arrived before its block. The resolver took that commit as C and logged "undecidable; not routine" at ERROR.

The coordinator ruled that this is the normal case after every restart. So "taken when undecidable" skips the divergence check in exactly that window, and an ERROR that fires on every routine restart teaches operators to ignore it. The fix is required before this rule enters any pin set.

The target behaviour is rs main bcb94e5e7, review items (a) and (c): tests `ch_an_undecided_commit_keeps_the_marker_and_a_restart_still_halts_on_its_conflict` and `ch_a_long_wait_on_the_committed_head_is_reported_once_a_minute`. Design note: /data/n42-build/perf/n42-26/CH-PENDING-COMMIT-DESIGN-20261217.md, approved with three conditions (below).

## Behaviour
- **Admission.** `CommitAdmission::Undecidable` is replaced by `Pending`. The resolver holds the verified CommitQC in a map keyed by view, capped at `PENDING_COMMITS_MAX` = 64.
  - The marker is not written and C does not move.
  - It is logged at INFO, not ERROR.
  - The gauge `n42_committed_head_pending_commits` shows the count.
- **Votes and proposals.** While any commit is pending, every Allow from `verdict` or `child_verdict` becomes `Wait::PendingCommit`. A Refuse stays a Refuse.
- **Re-deciding.** `redecide_pending` runs before every gated vote verdict, on the re-check tick (now armed while a commit is pending, not only while a vote is held), and after every import or check. For each pending commit, lowest view first:
  - at or below C's view, it must be an ancestor of C: decided means dropped; a conflict records the divergence;
  - above C, it must extend C: decided means the engine writes the marker through `admit_commit`, then `advance`; a conflict records the divergence.
  - Only a decided relation moves C. Only a decided conflict writes `committed_head.DIVERGED.json`.
- **Alarm.** A commit pending for more than 60 s gives an ERROR at most once a minute, naming its view and hash.
- **At the bound.** A further undecided commit is not tracked. It is logged at ERROR once a minute and votes keep waiting: never a silent drop. A later commit, or the next start's snapshot QC, is checked against C again.
- **Seed (condition 1).**
  - A verified marker is the decided head and stays C.
  - Every other verified source goes to `MarkerResolver::with_seed_sources`. Sources above C are held pending and decided at once from the node's own store. Sources at or below C are checked; a decidable conflict records the divergence, and an undecidable older source is only logged, so it never holds votes.
  - With no marker (a member upgraded from the pin, as m5 was; a fresh CP1 start), the highest verified source seeds C as before. The other verified sources are checked against it the same way.
  - The seed line now names every skipped source and its reason (m5's `skipped=1` was the pin's Round-1 `locked_qc.bin`).

## Conditions
1. **No-marker start.** Covered by the tests listed below.
2. **Fleet liveness.** Suppose all seven members restart, each with a snapshot QC above its marker.
   - The block of a commit QC is held durably by its R2 voters: AM35 makes the block durable before the R2 vote is signed (`persist_before_commit_vote`, state_machine.rs).
   - At start, the AM35 journal replay makes it canonical again. The native header store (`native_header_store.rs`) appends the native header of every canonical block, journal replay included. It is the store the resolver's links read.
   - So the pending entry is decided from the node's own store: at construction when the header is already on disk, otherwise at the first re-check after the replay, before anything is asked of a peer.
   - A member without the block gets it by range sync or catch-up.
   - The resolver gates only votes and proposals. No sync, serving or fetching path consults it, so a pending entry never blocks serving or fetching blocks.
3. **What goes on while C waits, and what is irreversible.** The engine's commit proceeds unchanged: execution of the committed block, the finalize FCU, the snapshot's `last_committed_qc` and the durable lock.
   - The finalize FCU and the durable lock raised to the CommitQC (`advance_durable_lock_on_commit` writes `locked_qc.bin`) are not undone by the node itself. Those are the two steps a later conflict flag cannot reverse.
   - It is the same as before this change, where the undecidable commit was taken.
   - A later decided conflict writes the flag, which stops every vote and proposal (Refuse `diverged`). Recovery is the operator rebuild by sync (runbook R5).
   - The marker file never records an undecided commit.

## Tests
Resolver unit tests:
- `an_undecided_commit_is_held_until_its_block_arrives`
- `a_pending_commit_on_another_chain_turns_diverged_when_its_block_arrives`
- `a_long_pending_commit_is_reported_once_a_minute`
- `pending_commits_are_bounded_and_votes_wait_at_the_bound`
- `with_no_marker_the_highest_verified_source_seeds_c_and_votes_go`
- `with_no_marker_two_verified_sources_in_conflict_record_the_divergence`
- `with_a_marker_a_higher_source_is_decided_from_the_own_store_at_start`

Engine test:
- `after_an_upgrade_restart_a_commit_before_its_block_is_pending_then_written`: the rehearsal-B shape. No marker, a Round-1 lock, C from the snapshot; the commit QC arrives before its block; the marker is not written and the vote waits; the header lands; the marker is written and the vote goes.

The old test `an_undecidable_commit_is_taken_and_reported` is removed, since that behaviour was ruled out.

Results: n42-consensus-service lib 621 passed, 7 ignored; n42-consensus all pass; clippy `-D warnings` clean.

## Second review (opus, 12-17) and fixes
1. **HIGH: a pending episode longer than `MAX_WALK` never recovered.** C does not move while a commit is pending; the engine keeps committing, so the newest commit can end up more than 1024 heights above C and stay WalkTooLong for good.
   - Fix: a pending or start-source commit is decided by a walk with no total bound, done incrementally.
     - Each re-decide walks at most `WALK_BUDGET` = 1024 headers in total, across all pending entries, and keeps a cursor per entry (valid while C is the same block). A long gap is decided over several re-decides.
     - A re-decide runs only while something is pending, at most once per 100 ms (`REDECIDE_EVERY`).
     - An entry found to extend C is remembered, so the engine's marker write admits it without a new walk.
   - Cost, measured (test `redecide_cost_at_the_read_budget`): a re-decide at the 1024-read budget takes 6.3-6.4 ms. The test ran twice in a release build on CPUs 160-191, against the real durable native header store with warm page cache and headers padded to about 0.6 KiB, so about 6 µs per header.
     - The 16-read remainder took about 70 µs.
     - A debug build is about 75 times slower (464-488 ms), and the test asserts timing only in release.
     - Re-decides run at most every 100 ms and only while a commit is pending, so they take at most about 6% of the loop's time.
     - The first draft (583e1ee8) used one walk of up to 2^20 headers and could hold the loop for seconds; it was replaced before merge.
   - Test: `a_pending_commit_beyond_the_vote_walk_bound_is_decided`. A gap of 1113 headers is decided on the second re-decide, and the test fails with the vote bound.
2. **MEDIUM: a lower pending entry whose block is on another fork and never reaches this node** stays pending: votes wait (fail-closed) and the 60 s ERROR names it, but no flag is written.
   - Not changed. The flag needs a decided relation, and the block's header is the only evidence of where it sits. A missing header may also come from this node's own unsynced header store, since appends are not fsynced.
   - Coordinator ruling (12-17): absence is never conflict evidence. Today's behaviour (votes wait, an ERROR each minute naming the entry) stays.
   - Follow-up (docs/01 open issue): fetch the header chain of a pending entry by hash from peers. It must be hash-checked, bounded and rate-limited, and never use an unlisted peer once the allowlist is on.
3. **LOW: memory/file drift after a start.** `set_committed_head_resolver` now raises the engine's `committed_head_view` to the resolver's C (`committed_view()`), so the marker file is never written at or below an in-memory C.
4. **LOW: a leader proposal can wait up to one 200 ms re-check tick** (`may_propose` is `&self`). Accepted.
- The review also asked that the durable lock be named alongside the FCU under condition 3 (done above).

## Delta review (opus, 12-17, ed33797d..9a5a1e6e): fixes
- **Blocking: start sources were decided against the start C only.** `with_seed_sources` advanced C through every source that extended the start C, without re-checking against the C the previous one set, and `drop_pending_up_to` dropped lower undecided entries.
  - Case: marker main[20], snapshot commit main[25] and a commit-domain lock fork[24] branching at main[20]. Both extended main[20], C ended at main[25], and no divergence was recorded.
  - Fix: each ready source goes through `admit_commit` against the current C (as the engine's marker path does) and advances only on Extends. `drop_pending_up_to` is removed: an entry leaves only when proven C's ancestor or when it moves C.
  - Tests: `start_sources_that_both_extend_the_start_c_but_conflict_record_the_divergence`, `an_undecided_lower_start_source_stays_pending_until_decided`.
- **(b) A lower view, or a lower height, never moves C.**
  - `admit_commit` used to return Extends for any commit at or below C's view without checking. It now always places the commit.
  - A commit consistent with C but not above C's height returns the new `CommitAdmission::Settled`: nothing is written and the engine keeps its marker.
  - `advance` never moves C to a lower height.
  - Test: `c_never_moves_down_and_a_lower_view_is_checked`.
- **(c) Overflow at the 64-entry cap.** A commit that cannot be held is an ERROR each time, and the node signs no vote and no proposal until it is restarted. The next start's seed checks the snapshot's last CommitQC again. Before, the commit was dropped with one ERROR a minute.
  - Test: `an_overflowed_pending_map_holds_votes_until_restart`.
- Not blocking, recorded as docs/01 issue 19: deep seed-source checks, the re-check timer reset by traffic, and the per-call budget in `admit_commit`. The header fetch by hash is issue 18.

## Next
- Second review (opus, commit/vote path) before merge.
- The rehearsal end-state numbers go to manual-inputs only after the coordinator confirms them.
