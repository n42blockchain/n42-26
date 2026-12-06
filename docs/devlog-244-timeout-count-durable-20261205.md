# devlog-244: the back-off count is durable with its Timeout (2026-12-05)

Follow-up to devlog-243 (#121). Liveness only: `c` sizes the view timer; no
vote, lock, floor or TC rule reads it.

## Problem

`c` (RoundState `consecutive_timeouts`) was durable only in
`consensus_state.json`, written on a non-commit view change
(`persist_view_change`), on commit and at a graceful stop. A timer expiry
raises `c` (`on_timeout` -> `round_state.timeout()`) and then journals and
sends Timeout(v) (`journal_timeout`: fsynced `vote_log.bin` watermark) before
any TC moves the view. A crash in that window restarted with the snapshot
written on entering v, one lower than the `c` the node had (live case: view
196, vote-log timeout 196, snapshot `c = 0`).

## Design decision: durable write (B), not recovery-time derivation (A)

(A) "if the vote-log timeout watermark equals the snapshot's view, add 1" is
not exact, for two independent reasons:

1. The AM42 announce (`announce_timeout`, start entry, catch-up return,
   leader that cannot build) writes the same Timeout(v) watermark through the
   same `give_up_view` -> `journal_timeout` path but does not count
   (`mark_timed_out`). Nothing durable told the two apart.
2. A snapshot in view v can be written after the Timeout: the graceful-stop
   snapshot (#121), commit snapshots and the sync-batch snapshot all carry
   the in-memory `c`, which already includes the expiry (or a commit's reset
   to 0). "+1" would then double count or undo the reset.

(B) as implemented:

- `RoundState` records `counted_timeout_view`, the view of the last timer
  expiry counted into `c` (set in `timeout()`; announce, repeats and resets
  leave it alone).
- `journal_timeout` calls the new `VoteLogWriter::record_timeout_count(view,
  c)` before the `record_timeout` watermark, so before the Timeout is signed,
  whenever an expiry was counted in this view and the durable `(view, c)` pair
  differs from the in-memory one. Repeats and the announce write nothing.
- `FileVoteLog` writes it to a new `timeout_count.bin` beside the vote log:
  one 32-byte record (`"N42C" | version 1 | pad | view u64 | c u32 |
  blake3[..12]`) overwritten in place, then fdatasync (the first write also
  fsyncs the directory). `vote_log.bin` keeps its 8/16/24/32-byte formats
  (AM43, pin rollback) and the pin never opens the new file.
- The snapshot gets `timeout_count_view` (serde default 0): the counted view
  its `c` already reflects.
- Restart (`ConsensusEngine::restore_timeout_count`, called by
  `bin/n42-node` on every start path): the journal's `c` wins iff its view is
  greater than the snapshot's `timeout_count_view` (newer than what the
  snapshot reflects) and not below the restored view (otherwise stale, e.g.
  next to an older-format snapshot). Capped at 128; the view timer is
  re-armed with the result.

Why the new fsync: no existing fsync on that path can carry 4 more bytes.
The vote-log watermark write is exactly 8 bytes into a fixed 32-byte file
whose sizes AM43 classifies, and the entry record (`view_entry.bin`) is only
written when the entry is not yet durable, which is the uncommon case. The
extra fdatasync happens once per counted expiry, i.e. only after a view has
already been lost to a full timer, never on the commit path.

## Exactness

- A snapshot written after the counted expiry in v (graceful stop, commit,
  sync batch, later view change) has `timeout_count_view >= v`, so the record
  for v is ignored and the snapshot's `c` (possibly reset by a commit) is used.
- A snapshot written before it (on entering v) has `timeout_count_view < v`;
  the record `(v, c)` was fsynced before Timeout(v) was signed, so it is the
  `c` the node had at the Timeout.
- Repeats do not count and write nothing; the record holds an absolute `c`,
  so a rewrite could not double count anyway.
- The announce does not count and writes nothing; the record stays at the
  previous counted view, which the snapshot already reflects.

## Tests

- n42-consensus: `e7a_timeout_is_journalled_before_broadcast` (count before
  watermark before broadcast, once), `timeout_count_announce_journals_no_count`,
  `timeout_count_restore_prefers_the_newer_record`,
  `timeout_count_after_restore_journals_only_changed_counts`,
  `round::tests::timeout_records_the_counted_view_and_its_journal_state`.
- n42-consensus-service: `crash_after_timer_timeout_restores_the_count_it_raised`,
  `graceful_stop_after_timer_timeout_restores_the_same_count`,
  `crash_after_am42_announce_keeps_the_uncounted_count` (real `FileVoteLog`
  and snapshot files, restart as `bin/n42-node` does),
  `snapshot_timeout_count_view_round_trips_and_defaults_to_zero`,
  `timeout_count_journal_round_trips_without_touching_the_vote_log`,
  `damaged_timeout_count_journal_reads_as_absent`.

## Remaining limits

- A `c` reset by a commit or a QC jump is durable only with the next snapshot
  (as before); a crash in between restores the last durable count.
- A torn or damaged `timeout_count.bin` reads as absent (single slot): the
  snapshot's count is used, at most one lower. It never refuses the start.
- An observer (inactive key) still counts expiries without a Timeout and
  without a journal write; its count is durable with the next snapshot.
- After a restart, the restored view's next timer expiry is a fresh expiry
  and counts once more unless the AM42 start entry already marked the view
  timed out (unchanged behaviour); its new count is journalled.

## Review follow-up (coordinator)

- A failed `record_timeout_count` no longer blocks the Timeout:
  `journal_timeout` logs a warn (view, c, error), leaves the count unmarked
  so a repeat retries it, and goes on to the watermark (still `?`) and the
  signature. Test: `timeout_count_write_failure_does_not_block_the_timeout`.
- A fresh start without a consensus snapshot ignores a leftover
  `timeout_count.bin` (previously `view >= restored view` accepted it and the
  first timer could back off up to 128): `restore_timeout_count` takes the
  snapshot's count view as an `Option`, `None` means no count record, and
  `bin/n42-node` passes `None` when no snapshot was loaded. Test:
  `timeout_count_without_a_snapshot_ignores_a_leftover_record`.
