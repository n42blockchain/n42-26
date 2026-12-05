# devlog-243: the pacemaker back-off count survives a restart

Date: 2026-12-05. Coordinator ruling, liveness only: align n42-26 with the
other two clients, which restore the consecutive-timeout count `c` after a
restart. Seen live: a node killed in the middle of a back-off restarted and
logged `pacemaker timer reset view=144 timeout_ms=12000 consecutive_timeouts=0`.

## What was wrong

`c` was already durable. `consensus_state.json` stores it, and the
orchestrator writes that snapshot (temp file, fsync, rename, directory fsync)
on every view change that a commit does not cover (`persist_view_change`,
AM38 item 9: "persist the current view and c") and on every commit. At start
`main.rs` passes `snapshot.consecutive_timeouts` to
`ConsensusEngine::with_recovered_state_and_vote_log`, which caps it at 128 and
puts it in the round state.

The restored count was then never used for the first timer:

1. The constructor left the pacemaker at the deadline `Pacemaker::new` sets,
   which is the base timeout.
2. The AM42 start entry (`enter_live`, run once a quorum of peers is
   connected) re-armed the view with `reset_for_view(view, 0)`. That call
   printed the `consecutive_timeouts=0` line seen live.

## Design decision: durable point

The count stays in `consensus_state.json`, the record that already holds the
entered view (`current_view`). It is written atomically with the view, under
the snapshot's existing fsync, on every view change. So no new write and no
new fsync are needed. The two other candidates were rejected:

- `view_entry.bin` is written only before the first signature in a view
  (`ensure_view_entry_durable`). A node waiting out a back-off may sign
  nothing in its view, so the record can name an older view and an older
  `c`. Adding a field would also need a new slot version or a trailer.
- `vote_log.bin` has fixed sizes (8/16/24/32 bytes) that AM43 classifies, and
  the pin reads that file. A new field would change the journal format.

The snapshot field now has `#[serde(default)]`, so a snapshot without it
loads with `c = 0`.

## Change

- `ConsensusEngine::with_recovered_state_and_vote_log` arms the restored
  view's timer with `arm_view_timer(recovered_view)`, which is `timeout(c)`
  with the capped count. Before, it only synced the back-off group.
- `ConsensusEngine::enter_live_at_start` is the AM42 item-1 entry for a start
  with a stored view. It arms `timeout(c)` instead of the base timeout.
  `enter_live` (a return from catch-up) still arms the base timeout, as
  AM42 (a) says. Both keep `c`.
- The orchestrator's `run_am42_entry(at_start)` calls the start variant only
  from the `start_entry_pending` path. The start line now logs `c`.

`c` only sizes the view timer. No vote, lock, floor or TC rule reads it.

## Tests

- `restart_mid_backoff_restores_consecutive_timeouts_and_armed_timeout`
  (consensus-service, orchestrator/tests/am42_rejoin.rs). The setup is
  Profile 1, n = 4, base 12 s, max 60 s. The node goes through three
  TC-driven timeouts, and each `ViewChanged` persists the snapshot, so
  `c = 3` and the armed timeout is 24 s because g = 2. The node is then
  dropped without a shutdown snapshot and restarted from
  `consensus_state.json`. After the AM42 start entry, the view, `c` and the
  armed timeout match the values before the crash.
- `restored_consecutive_timeouts_are_capped_and_arm_the_first_timer`
  (n42-consensus, state_machine.rs). A restored `c = 1000` reads as 128. The
  constructor and the start entry arm `timeout(128)`, and a catch-up entry
  still arms the base.
- `snapshot_without_consecutive_timeouts_reads_as_zero` (persistence.rs). A
  snapshot JSON without the field loads with `c = 0`.

## Status and follow-ups

Done: the count is restored and arms the first timer after a restart.
Not changed: the graceful-shutdown snapshot stores `c` as it stands. If the
node already timed out in its view, that is `c + 1`, so after the restart its
first timer is one back-off step longer.
