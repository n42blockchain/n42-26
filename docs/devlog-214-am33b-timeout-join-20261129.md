# devlog-214: AM33(b) f+1 timeout join for the current view (2026-11-29)

## Rule

AM33(b), as clarified 2026-11-29: a member that holds at least f+1 valid Timeouts for its current view v and
has not itself timed out v times out v at once (`c += 1`), however it entered v: by a QC, by a TC it formed,
by a received TC (NewView), or through the f+1 future-timeout (weak-sync) path.

## Audit of origin/main (1226237)

- The only f+1 rule was the weak-sync jump in `collect_future_timeout` (timeout.rs:103-122): f+1 verified
  Timeouts for a *future* view jump the member to that view and call `on_timeout` there. It complied.
- `process_timeout` (current view) only formed a TC at n-f; it had no f+1 join. A member already in v that
  collected f+1 Timeouts for v kept waiting for its own timer. This held for every entry path (QC jump,
  Decide/commit QC, own TC, received NewView TC): Timeouts for v that arrived before entry were buffered in
  `future_msg_buffer` and replayed into the collector by `advance_to_view`, but reaching f+1 there did nothing.
- n42-26's `TimeoutMessage` carries only `high_qc`, no TC; the "TC embedded in a Timeout" path does not exist.
  A Timeout's high QC enters v through the QC jump path, covered by the QC test.

## Change

- `process_timeout`: after counting a verified current-view Timeout, if no TC forms and the count reaches
  `fault_tolerance + 1` and `may_join_timeouts(view)`, call `on_timeout()`. That is the timer path exactly:
  TimedOut phase, `c += 1`, timer re-armed at `timeout(c)`, E7a journal before the broadcast, the vote gates
  closed, and the own Timeout counted (it may complete the TC).
- `may_join_timeouts(view)`: current view, phase not TimedOut, no E7a record for the view
  (`timed_out_in`, covers a restored journal after restart), and the local key is a member of the view's set.
- The weak-sync path now calls `on_timeout` only when `may_join_timeouts` still holds, so a join already
  triggered while counting the reports does not re-broadcast.
- Because buffered Timeouts are replayed through `process_timeout` on entry, f+1 Timeouts that arrived
  before entry make the member time out at once on entry, on every path.

## Tests (n42-consensus lib, single engine, n = 7, f = 2)

- `am33b_f_plus_one_current_view_timeouts_join`: two Timeouts do not join, the third does; journalled
  before the broadcast; one broadcast.
- `am33b_join_on_entry_by_qc`: f+1 buffered Timeouts, entry by a Timeout high-QC jump; times out on entry,
  `c` = 1 (QC jump resets, join counts one).
- `am33b_join_after_entry_by_own_tc`: two buffered Timeouts counted on entry by the node's own TC, the third
  after entry joins; `c` = 2 (a TC does not reset).
- `am33b_join_on_entry_by_received_tc`: f+1 buffered Timeouts, entry by NewView; times out on entry.
- `am33b_weak_sync_entry_times_out_once`: weak-sync entry gives one Timeout and `c` = 1.
- `am33b_already_timed_out_does_not_time_out_again`: neither a TimedOut node nor one with only the E7a
  record times out again.
- Four of these fail on origin/main (the weak-sync and already-timed-out ones pass there).
- `am42_own_timeout_that_completes_a_tc_is_still_published` assumed two Timeouts at n = 4 (f+1) leave the
  node idle; its own Timeout now comes from the join, with the same AM42 item 5 assertions.

Results: `cargo test -p n42-consensus --lib` 332 passed; `--test integration_test` 67 passed;
`cargo test -p n42-consensus-service` passed; clippy `-D warnings` clean on both crates.

## Next

- Cross-client vector for the current-view join, if gov5 or n42-rs cut one.
