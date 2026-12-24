# devlog-282: plan-None journal-open marker (§5.1(b)), 2026-12-14

## Design decisions
- **Problem.** AM43 rule 5 refuses a durable lock (`locked_qc.bin`) beside an empty vote log. A plan-`None` start
  (not Profile 1, observer, or single member) writes the lock before the first R2 record (AM35). A kill -9 in
  between left a directory that never started again (reviewer shapes B and B').
- **Marker inside `vote_log.bin` (option b).** A first version (fc2a9207) used a separate `journal_open.bin`, which
  could outlive a lost vote log: a voted member whose log was gone would read as "missing" and vote again in views
  it voted in. The marker is now a fifth vote-log field: the all-zero 32-byte log becomes 40 bytes with bytes 32..40
  = `N42OPEN1`, written and fsynced (directory synced) before consensus starts, only on a missing journal with plan
  `None`, and never on a log with records. Losing the log loses the marker.
- **No floor, no decision change from the marker itself.** The four fields read as before. Floor, Abstain and
  `VOTE_FLOOR_UNKNOWN` parsing are unchanged. `FileVoteLog` writes offsets 0..32 only and keeps the length. Every
  reader refuses a 40-byte log whose last 8 bytes are not the mark.
- **Rollback hold (coordinator ruling after the outside review).** A voted log replaced by a 40-byte marked empty
  log (an older first-start copy, or another member's fresh log), with `locked_qc.bin` and `view_entry.bin` kept,
  classified as "missing". It re-entered view 17 with the R1 clock back at the snapshot's value and signed a second
  Round-1 vote in 17.
  - Rule: a start that is "marked, records all zero, durable lock present" signs nothing at or below the highest
    view it can show it reached.
  - Implementation: `ConsensusEngine::hold_votes_through(restart_view)` sets the AM43 vote floor to
    max(restart view, lock view, both vote clocks, current floor). The restart view already covers the snapshot
    view, the vote clocks, the view-entry record and a lock above the view.
  - The floor is journalled (`record_vote_floor`) before the engine takes it, after `restore_restart_view` and
    before the orchestrator runs.
  - A legal crash loses at most the restart view's participation.
  - **Why the floor, not the R2 clock.** The ruling said to raise both vote clocks. An R2 watermark above the lock's
    view would make the lock-journal guard (`restart_lock`: lock below lcvv) refuse the next start. The floor gives
    the same effect: no Round-1 vote, CommitVote or proposal at or below it.
  - Once the floor is journalled, the log has a non-zero record, and later starts classify as `Present` with
    plan `Floor`.

## Implementation
- `persistence.rs`:
  - `VOTE_LOG_OPEN_BYTES = 40` and `JOURNAL_OPEN_MARK`.
  - `load_journal_open`, `record_journal_open` (idempotent; refuses a log with records).
  - `load_vote_log` and `FileVoteLog::open` accept 40 bytes only with the mark.
  - `classify_journal`: a lock beside an empty log counts as missing only with the mark.
- `main.rs`:
  - The plan-`None` branch writes the marker on a missing journal.
  - `hold_votes_through_restart` is computed after the durable lock is read, and applied after
    `restore_restart_view`. It logs a warning with the floor.
- `vote_floor.rs`: `hold_votes_through`. `orchestrator/mod.rs`: pass-through.
- Tests:
  - Reviewer patches (lock-journal guard; plan-none-marker review, 4 tests).
  - `a_voted_marked_member_whose_vote_log_is_removed_is_refused`.
  - The reviewer's rollback test is flipped to assert no second Round-1 vote and a journalled floor
    (`review2_an_older_marked_log_beside_the_kept_lock_does_not_resign_round1`).
  - `am43_journal_open_marker_admits_a_lock_beside_an_empty_log`.
  - `vote_log_rejects_corrupt_lengths` covers 39/40-without-mark/41.

## Downgrade note
(Since devlog-308 every start that may sign marks the log, whatever its plan; what follows is the state before.)

Pin 675a9448 refuses a 40-byte vote log cleanly ("invalid vote log length 40; expected 8, 16, 24 or 32 bytes"). A
directory started with plan `None` on this build therefore cannot run on the pin. Profile-1 validators on chain
94 take plan `Floor`/`Abstain`, are never marked, and keep 32-byte logs. (Since devlog-294 a Profile-1 validator started
with floor 0 on a new chain has a 40-byte log with another marker, `N42NEWK1`, until its first record; see the upgrade
notes there. Chain 94 is not affected.) Not covered (accepted): directories already
in "all-zero log + lock" before the upgrade stay refused.

## Problems
- CI b1a4e950: `FileVoteLog::open` accepted any 40-byte file; it now checks the mark (737b2e45).

## Status / next
- Head with main 99f8ae02 merged in; CI on the new head, then the reviewer gets the delta.
