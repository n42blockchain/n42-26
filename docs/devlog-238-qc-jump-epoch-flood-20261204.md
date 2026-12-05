# devlog-238: QC jump across thousands of epochs (epoch flood), 2026-12-04

## Incident (mxcp1s v3, chain 94, n=4, Profile 1, epochLength 200)

A node at view 8 received a message carrying a verified QC at view
14,701,376 and logged `QC-based view jump ... current_view=8
target_view=14701377`. The jump had to cross 73,506 epoch boundaries.
`advance_epochs_through_view` looped once per boundary: one
`carry_epoch_forward` (with its own `epoch advanced with unchanged validator
set` info line), one `epoch transition at view boundary` info line and one
`EngineOutput::EpochTransition` per boundary into the bounded output
channel. The channel (capacity 1024) filled, `emit` gave up after three
500 µs retries (`consensus output channel remained full after retries
output="EpochTransition"`), and the error went back to the orchestrator
(`error processing consensus message`).

Range catch-up had already done the same before the jump:
`advance_epochs_for_committed_view` at view 14,700,632 started the same loop
(4,189 transitions at 07:30:25, then `could not advance epochs for an
imported catch-up block`, 93 times in the log).

Log totals: 73,507 `epoch transition at view boundary`, 73,507 `epoch
advanced with unchanged validator set`, 69,249 orchestrator `epoch
transition: validator set updated` lines, 175 `remained full after retries`,
62 QC-jump attempts. The view stayed at 8 from 07:30:44 until 07:32:38.7,
when the epoch manager finally reached the target and the jump went through
(view 8 to 14,701,457); the node voted normally from 14,701,472.

## What a failed jump left behind (code at 0fd38f60 = d20b4590 for these paths)

`try_qc_view_jump` -> `jump_to_verified_qc`, in order:

1. `note_verified_qc(qc)`: verified-binding cache entry (harmless).
2. `round_state.update_locked_qc(qc)`: the in-memory lock was raised to the
   QC at 14,701,376 on the first attempt, before any output was sent. So
   the lock did advance while the view did not.
3. `reset_consecutive_timeouts()`: back-off counter reset; the view-8 timer
   was not re-armed, so the node kept timing out at view 8 every 6 s with a
   reset back-off.
4. `emit(SyncRequired)`.
5. `advance_to_view(target)`: `previous_prepare_qc = prepare_qc.take()`,
   `held_prepare_qc` and `held_self_commit_vote` dropped although the node
   stayed in view 8; then the per-boundary loop. Each iteration changed the
   epoch manager first (`carry_epoch_forward`: history insert + trim to 32,
   `current_epoch += 1`) and emitted second, so the failing iteration left
   one epoch advanced without its output. With the channel drained by the
   orchestrator between messages, each attempt moved the epoch about one
   channel's worth (1024) further: first new_epoch of successive bursts
   4190, 5214, 6238, 7262, 8286, 10335, ... The error returned before
   `round_state.advance_view`, so the view, phase, timer, collectors,
   equivocation trackers and buffered messages stayed at view 8, and
   `ViewChanged` was never emitted.

Consequences while the epoch was ahead of the view:

- Leader and committee selection, verification: on Profile 1 the epoch
  manager has `fixed_membership`, so `validator_set_for_view` and
  `known_validator_set_for_view` return the current set for every epoch,
  and the set never changed. Leader selection (`leader_in_set(view,
  set)`) and QC/TC verification at view 8 were therefore unaffected. On a
  chain without fixed membership the same state would have been worse:
  epoch 0's set was trimmed out of the 32-entry history after 32 advances,
  so `known_validator_set_for_view(8)` returns `None` (no strict TC for view
  8) and `validator_set_for_view(8)` falls back to the current set with a
  warning.
- Commits while at view 8 (the Decide path also moved the lock): Decides
  for 14,701,392 ... 14,701,456 went through `process_decide`, which
  verifies the CommitQC, emits `SyncRequired` ("large view gap detected"),
  then `update_locked_qc`, `round_state.commit`,
  `advance_durable_lock_on_commit`, emits `BlockCommitted`, and only then
  calls `advance_to_view(decide.view + 1)`. That advance hit the same
  per-boundary epoch loop and failed on the full channel, so each Decide
  left lock, durable lock and last committed QC at its view (and the epoch
  partly advanced) with the view still 8. The slot notifier reported
  `epoch=13405`, `epoch=27741`: the partial epoch. `NewView` (`received
  NewView, advancing old_view=8 new_view=14701392`) did the same: lock
  raised from the TC's high QC, then the failing advance.
- Snapshot: never recorded the partial epoch or the raised lock. `persist_view_change` runs
  only on `ViewChanged` (never emitted), and the 21 commit-time
  `save_consensus_state` calls were refused with `refusing to persist
  invalid snapshot: locked_qc.view (14701392) > current_view (8)` (the
  durable lock was raised by the commit while the view was 8).
- Journal: the vote log and the view-entry journal record views, not
  epochs; the jump itself writes neither (the lock is offered as a view
  entry only before the first signature in a new view). The node kept
  signing `Timeout(8)` (vote-log timeout watermark 8), which is correct for
  the view it was in.

## Fix

### Epoch manager: one arithmetic step

`EpochManager::advance_to_epoch(target)` (crates/n42-consensus/src/validator/epoch.rs)
moves straight to the target epoch: the staged set (if any) activates at
the first boundary, every later boundary carries the set forward, and only
the history entries that survive the trim (the newest
`max_historical_epochs`, at most 256) are written. The result is exactly
the per-boundary result (tested against the step-by-step path, including a
sparse older history and a staged set). It returns an `EpochAdvance { from,
to, membership_changed }` and logs nothing.

### Engine: coalesced, reserved, all-or-nothing

crates/n42-consensus/src/protocol/state_machine.rs:

- `advance_epochs_through_view` calls `advance_to_epoch` once, updates the
  local index once, logs one `epoch transition at view boundary` summary
  (`from_epoch`, `new_epoch`, `epochs_crossed`, `membership_changed`) and
  returns an `EpochTransition` only when membership changed. With an
  unchanged set the orchestrator has nothing to rebind; it reads the epoch
  number from the engine (below).
- `reserve_output` reserves a channel slot (`try_reserve_owned`, same
  bounded retry as `emit`). Sending through a permit cannot fail.
- `jump_to_verified_qc` reserves SyncRequired, the EpochTransition (only
  when a staged set will activate) and ViewChanged before touching
  anything. A full or closed channel returns the error with view, lock,
  back-off, prepare QCs, epoch manager and timers untouched; the next
  message carrying the QC retries the whole jump.
- `advance_to_view` reserves the EpochTransition slot (when one will be
  emitted) and then runs the infallible `advance_to_view_reserved`. The
  transition is sent after the state change and before buffered-message
  replay outputs. Every caller (Decide, NewView, TC, QC jump) gets the same
  atomicity.
- `reserve_view_advance` / `finish_view_advance` reserve the
  EpochTransition and ViewChanged slots and then advance and send
  ViewChanged without failing. The QC jump, `process_decide`,
  `process_new_view`, `advance_with_tc` (TC formation) and the leader's
  `try_form_commit_qc` reserve all their outputs (SyncRequired,
  BlockCommitted, the Decide / NewView broadcast, EpochTransition,
  ViewChanged) after verification and before the first
  state change. A full channel therefore leaves lock, commit, epoch and
  view all where they were; the next Decide, NewView or QC retries. A
  commit carrying validator changes reserves the EpochTransition slot
  conservatively, because it may stage a set before it advances.
- `advance_epochs_for_committed_view` (range catch-up) uses the same path:
  O(1), one log line, at most one output, nothing changed on a full channel.

Nothing in a jump depends on its distance any more: pacemaker re-arm,
`future_timeout_collectors.retain` (bounded by the future window),
`future_msg_buffer` (bounded by `MAX_FUTURE_MESSAGES`), late-evidence
pruning (bounded window), and the orchestrator's single snapshot on
`ViewChanged` are all constant; the jump writes no journal entry. QC
verification and the vote floor are unchanged.

### Orchestrator

crates/n42-consensus-service/src/orchestrator/consensus_loop.rs:
`sync_epoch_side_effects` runs on every `ViewChanged` and after each
catch-up epoch advance (orchestrator/mod.rs): it stages the scheduled set
for `current_epoch + 1` when none is staged and refreshes the RPC epoch
status. That replaces what the per-boundary `EpochTransition` did for
unchanged membership. The `EpochTransition` handler is unchanged for real
membership changes. `n42_epoch_transitions_total` (renamed `n42_epoch_membership_changes_total` in devlog-241) now counts membership
changes only.

## Alternatives considered

- Emit one EpochTransition per jump always: simpler, but the orchestrator
  handler does network work (peer rebinding) for nothing on Profile 1;
  reading the epoch on `ViewChanged` is enough.
- Make the EpochTransition emit best-effort (log and continue): avoids the
  stall but loses outputs silently and still leaves the jump half-applied
  when SyncRequired/ViewChanged fail. Reservation gives real atomicity.
- Apply state, then emit, and swallow emit errors: the jump would never be
  lost, but the orchestrator would miss ViewChanged (no snapshot, stale
  timers on its side). Reservation keeps both properties.

## Tests

crates/n42-consensus/src/protocol/qc_jump_epochs_tests.rs (live numbers:
view 8, QC 14,701,376, epoch length 200, output channel 8):

- `a_qc_jump_across_73k_epochs_lands_in_one_step_and_votes`: lands at
  14,701,377, epoch 73,506, lock at the QC, history bounded, no
  EpochTransition, SyncRequired + ViewChanged, then the node votes for the
  leader's block.
- `a_full_output_channel_leaves_the_jump_unapplied_and_a_later_message_completes_it`:
  view 8, lock 0, epoch 0, no history entry after the refused attempt; the
  retry completes.
- `a_closed_output_channel_leaves_the_jump_unapplied`.
- `adopt_verified_qc_jumps_across_73k_epochs_atomically` (PR #112's path).
- `a_catch_up_epoch_advance_across_73k_epochs_is_one_step`: needs no
  channel slot with an unchanged set (works with a full channel).
- `a_membership_change_across_many_epochs_emits_one_transition`: one
  EpochTransition for the final epoch, local index follows the new set; a
  full channel refuses `advance_to_view` and the catch-up advance with the
  staged set still staged.

- `a_far_decide_with_a_full_channel_moves_nothing_and_the_retry_commits`:
  the Decide path refused whole (no lock, no commit, no epoch), then the
  retry commits once, lands at 14,701,377, epoch 73,506, no
  EpochTransition. (On main this full-channel case already failed before
  the lock, at the gap SyncRequired; the live case needed room for the
  first outputs and not for the epoch flood, which no longer exists.)

The first six fail on origin/main and pass with the fix.

crates/n42-consensus/src/validator/epoch.rs:
`advance_to_epoch_matches_the_per_boundary_path`,
`advance_to_epoch_is_bounded_by_history_not_distance` (10^7 epochs).

crates/n42-consensus-service/src/orchestrator/tests/qc_adopt.rs:
`a_far_cp1_anchor_crosses_73k_epochs_in_one_step` (CP1 anchor seeding),
`a_far_fetched_commit_qc_with_a_full_channel_is_retried_whole`,
`a_far_jump_stages_the_scheduled_next_epoch_on_view_changed`.

Two existing tests now expect zero EpochTransitions for boundaries without
a membership change. `cargo test -p n42-consensus -p n42-consensus-service`
passes (including `qc_adopt_cold_start`), `cargo clippy --all-targets -- -D
warnings` is clean.

## Paper conformance questions (answered from this branch)

### 1. Is the entered view journalled durably before any signature in it?

Yes, on every path, lazily: the entry is written before the first
signature in the new view, not at the jump. A jump signs nothing.

- Entry certificate: the QC, TC or JC the node entered its view by
  (`EntryCertificate`, crates/n42-consensus/src/protocol/view_entry.rs:1-18;
  a QC at `v` enters `v + 1`, a TC at `v` enters `v + 1`, a JC enters
  `min(view_i)`). It is the same idea as rs's entry certificate.
- Persisted in `view_entry.bin` by the node's `VoteLogWriter`
  (crates/n42-consensus-service/src/persistence.rs:947 `record_view_entry`
  -> crates/n42-consensus-service/src/view_entry.rs:500 `write`: `write_at`,
  then `sync_data` (fdatasync) at :518 and a parent-directory sync at :520
  on the first write). A failed write is an error, and the caller does not
  sign.
- Gate: `ensure_view_entry_durable(view)`
  (crates/n42-consensus/src/protocol/view_entry.rs:222) makes the best held
  certificate durable when the journal does not yet back `view`. Held
  certificates are offered from `offer_held_certificates` (:201): the lock,
  the durable lock, the last CommitQC and the highest verified TC. It runs
  before every signature in a view: proposal (proposal.rs:205), leader
  self-vote (proposal.rs:276), follower vote (proposal.rs:673), CommitVote
  (state_machine.rs:1273, `persist_before_commit_vote`), Timeout
  (timeout.rs:307) and NewView (timeout.rs:655).
- Message QC jump: `jump_to_verified_qc` sets the lock to the QC
  (state_machine.rs:1727), so the lock is the held entry certificate for
  `qc.view + 1`. Test: `the_message_qc_jump_journals_its_entry_before_the_first_vote`
  (journal `[entry:qc:14701376, vote:14701377]`).
- Fetched-QC adoption (`adopt_verified_qc` from range_sync.rs) and CP1
  anchor seeding (`adopt_cp1_anchor_qc` -> `adopt_verified_qc`): the same
  jump. Tests: `an_adopted_far_qc_journals_its_entry_before_the_first_timeout`
  (`[entry:qc:14701376, timeout:14701377]`) and the existing
  `adopted_qc_above_the_view_jumps_locks_and_journals` (qc_adopt.rs).
- TC advance: `advance_with_tc` and `process_new_view` offer the TC as the
  entry and call `ensure_view_entry_durable(next_view)` before the leader
  signs NewView (timeout.rs:655). Test:
  `a_tc_advance_journals_the_tc_before_any_signature_in_the_new_view`
  (every index: `entry:tc:8` before NewView(9) or Timeout(9)).

No fix was needed.

### 2. After a TC, does the new leader propose at once or wait?

At once, in protocol terms: there is no Delta wait and no collection of the
highest lock beyond the TC. The orchestrator starts the payload build on
`ViewChanged` when this node leads the new view
(crates/n42-consensus-service/src/orchestrator/consensus_loop.rs:1848). It
waits only for validator peer connectivity and the warm-up floor
(orchestrator/mod.rs:3258 `evaluate_leader_build_wait`), then proposes
when the block is ready (`on_block_ready`, proposal.rs).

- high_qc selection: every Timeout carries the sender's lock
  (timeout.rs:289). The TC keeps the highest QC among its timeouts
  (quorum.rs:513/553). On TC formation and on NewView the lock is raised to
  it (timeout.rs:644 and :536; `update_locked_qc` never lowers it,
  round.rs:279).
- The proposal's justify is the leader's lock at proposal time
  (proposal.rs:182). It may be above the TC's high_qc: a late
  Timeout(v) reaching the leader after the TC raises its lock
  (timeout.rs:323, `adopt_qc_if_higher`, state_machine.rs:1183). So do the
  QCs carried by late PrepareQC, Proposal and NewView messages
  (`adopt_late_qcs`, state_machine.rs:1157).
- The follower checks `justify_qc.view >= locked_qc.view`
  (`is_safe_to_vote`, round.rs:288, applied at proposal.rs:406;
  `deferred_vote_is_safe` / `extends_justify` at proposal.rs:867/899 for
  deferred votes).
- If a higher lock sits outside the TC's 2f+1 timeouts, its holders (at
  most f honest ones, since the TC holds 2f+1 of 3f+1) reject the proposal
  with `SafetyViolation`. The other 2f+1 can still certify it when they are
  all honest and online. When they cannot (some of them Byzantine and
  silent), the view times out. The higher-lock holders' Timeouts then carry
  their lock, so it reaches every node, either through the next TC's
  high_qc or through late-Timeout adoption at the next leader. The protocol
  stays live after GST, with at most one extra view per such episode. What
  it does not have is the paper's optimistic responsiveness in this corner
  case, because no leader waits Delta to collect locks first. The behaviour
  is unchanged in this PR; nothing here is clearly a bug.

## Follow-ups

- `commit_pending_changes` can still fail after the lock and commit are
  recorded in `process_decide` / `try_form_commit_qc` (an invalid local
  transition); that ordering predates this change and is left as is.
- The f+1 join path (`process_timeout`) calls `advance_to_view`, which is
  atomic by itself; it raises no lock before it.
- The adopt path for a CP1 anchor consumes the anchor even when the jump is
  refused; at start the channel is empty, so this does not happen in
  practice, and a later message carries the QC anyway.
- `carry_epoch_forward` keeps its per-call info line for single-step
  callers (Profile 1 header gate tests); the engine no longer calls it.
