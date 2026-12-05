# devlog-242: consensus review backlog (proposal record, seal cancellation, view reports, commit order, CP1 anchor retry)

Date: 2026-12-05. These are the low-severity review items left after #113 and
devlog-241. Each item was first checked on main `532b9b4`. Only the real
issues were fixed, and each fix has a test that fails without it.

## 1. `last_proposal` was recorded before the Proposal was emitted (real)

`on_block_ready` (crates/n42-consensus/src/protocol/proposal.rs) set
`last_proposal = (view, block)` before `emit(Proposal)`. The orchestrator
grants the block's publish permit on `proposed_block(view) == block`
(`propose_built_payload`). So if the output channel was full or closed, the
block was published even though its Proposal never left the node. The record
is now written after a successful emit. A Proposal emitted before a later
error (for example in `try_form_prepare_qc`) is still recorded, so the
orchestrator's rule "the permit follows what the engine signed" still holds.

Safety does not change. The self-vote is recorded and the view is reserved
durably before the signature, so `may_propose` refuses a second proposal in
the view whether the emit worked or not.

Test: `a_proposal_lost_to_a_full_output_channel_is_not_reported_proposed`
(propose_gate.rs).

## 2. A failure after the header is signed loses the view (by design, documented)

The leader does not re-publish the signed block. Before the publish permit,
every failure point in `handle_built_payload` is one of two kinds:

- A deterministic check of the exact signed bytes. These are the block's own
  result filing, linkage, the bad-block cache, serialization, the native
  header lookup, the Gov5 encoding and the local `new_payload(Valid)`. A
  retry of the same signed block would fail the same way.
- The engine refusing to propose. After that the block must never leave the
  node (devlog-240).

The seal mark is final, so no second header is signed in the view, and the
pacemaker leaves the view by timeout. That is the HotStuff-2 outcome for a
silent leader.

After the permit, transport failures are per copy (direct, gossip, Gov5).
Each one is logged and the other copies still go out.

The behaviour is pinned by the existing tests
`h2_p1_a_failed_emit_after_the_seal_never_seals_a_second_block_in_the_view` and
`h2_p1_a_retry_with_a_different_qc_is_not_sealed_again`. The rationale is now
in the doc comment of `handle_built_payload`.

## 3. A build task cancelled while a seal grant is in flight (real)

The task asked through `publish_gate::ask` and created its `SealPermit` only
after the answer arrived. Suppose the orchestrator decided `true` (the
oneshot send succeeds while the receiver lives) and the task was then
dropped before it polled the answer. The grant was lost, and the engine's
mark stayed `seal_in_flight`. Every later seal in the view was refused with
`SealInFlight`.

`ask_seal_permit` (execution_bridge.rs) now creates a `PendingSealPermit`
guard that holds the answer receiver from before the request is sent. On
drop, the guard closes the receiver and then calls `try_recv`. If a grant
had already arrived, the guard reports `SealAborted`. Otherwise the closed
receiver makes the orchestrator's `decide` return false, and
`handle_seal_check` releases the mark itself.

On a grant, the guard becomes the `SealPermit` with no await in between. A
refusal is never reported back. Reporting it would be unsafe:
`abort_seal(view, block)` could then release another holder's mark for the
same block hash.

Tests (`seal_permit_tests`):
`a_seal_grant_that_reaches_a_cancelled_task_is_released`,
`a_seal_request_cancelled_unanswered_or_refused_reports_nothing`,
`a_granted_seal_request_becomes_the_permit`.

## 4. View-report events on a full event channel (real drop, no wedge)

`NetworkService::emit_event` dropped `ViewReportRequest` and
`ViewReportResponse` when the data event channel was full. It logged the
generic "event channel full" warning and counted
`n42_network_event_drops_total`.

This cannot wedge the node:
- The requester starts a new round every 2 s (`VIEW_REPORT_ROUND_INTERVAL`)
  with a fresh nonce. It completes on the first round with 2f+1 counted
  replies, so a lost reply only delays the floor. The existing test
  `v14_1_floor_from_three_members_is_journalled_and_final` covers a round
  that misses a reply followed by a round that completes.
- On the responder, an unanswered queue entry expires after 5 s
  (`ServeQueue::PENDING_FOR`).

Both events now join the bounded data backlog (`event_uses_data_backlog`,
up to `MAX_PENDING_DATA_EVENTS`), like the other request/response events. The
run loop delivers them as the channel drains.

Test: `view_report_events_wait_in_the_backlog_when_the_event_channel_is_full`
(n42-network service.rs).

## 5. #113 leftovers

(a) **The commit acted on before the changes were staged (real).** In both
`process_decide` (decision.rs) and `try_form_commit_qc` (voting.rs), the
steps ran in this order:

1. `round_state.commit` (with the lock update on the Decide path)
2. `advance_durable_lock_on_commit`
3. `commit_pending_changes()?`

The third step is the commit's only fallible step: `validate_transition`
or `stage_next_epoch` can refuse. When it refused, the engine was committed
and durably locked, but sent no BlockCommitted or Decide and did not advance
the view. The staging now runs first. A refused transition therefore leaves
the lock, the commit, the view and the outputs unchanged.

Tests: `test_decide_with_unstageable_changes_commits_nothing` and
`test_commit_qc_with_unstageable_changes_commits_nothing` (state_machine.rs).
Both remove 2 of 4 validators, which leaves no quorum overlap.

(b) **CP1 anchor adoption was not retried (real).** `adopt_cp1_anchor_qc`
`take()`s the anchor. `adopt_verified_qc` fails only when its output
reservation fails, and it leaves the engine untouched (devlog-238). Before
this change, such a failure started the node without the anchor. Now the
anchor is kept and retried at the top of each loop iteration, after the
loop has drained outputs. After `CP1_ANCHOR_MAX_ATTEMPTS` (8) refusals the
node starts without the anchor, as before.

Tests: `a_cp1_anchor_refused_for_a_full_output_channel_is_retried` and
`a_cp1_anchor_retry_is_bounded` (tests/qc_adopt.rs).

(c) **The f+1 join stages before it broadcasts (not real).** Both AM33(b)
join paths call `on_timeout` → `give_up_view` → `sign_and_emit_timeout`:

- the current-view join (`process_timeout`, timeout.rs)
- the weak-sync join (`collect_future_timeout`): it builds the JC and offers
  it as the entry certificate, then advances to the view, then joins

`sign_and_emit_timeout` runs `journal_timeout` (E7a record and view entry,
durable) before it signs and emits. The current-view path was already pinned
by `am33b_f_plus_one_current_view_timeouts_join`. A new test,
`am33b_weak_sync_join_journals_before_the_broadcast`, pins the weak-sync
path.

## Status

All items are addressed. Files touched: n42-consensus (proposal.rs,
propose_gate.rs, decision.rs, voting.rs, state_machine.rs tests),
n42-consensus-service (execution_bridge.rs, range_sync.rs, mod.rs,
tests/qc_adopt.rs) and n42-network (service.rs).
