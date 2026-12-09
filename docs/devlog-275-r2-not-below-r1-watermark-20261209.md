# devlog-275: vote watermarks for both phases after a stale restart (AM48 1.5a, 2026-12-09)

## Problem

A restart enters the snapshot view (`restart_entry_view` returns the
snapshot's `current_view`), while `last_voted_view` comes from the vote log,
which can be ahead of the snapshot. `RoundState::may_commit_vote_in(v)` checked
only `v > last_commit_voted_view` plus `vote_permitted(v)`, so after a stale
restart (snapshot view 15, vote log: Round-1 vote for C in 16) a PrepareQC(15, B)
for a sibling of C was answered with CommitVote(15, B). With f Byzantine and two
honest commit votes this completes a CommitQC that conflicts with C's chain.

No disk fault is needed. Proposal(16, C) arrives early and is buffered; the
NewView(16) advances the view and replays it inside the same engine event, so
`vote:16` is fsynced before the orchestrator handles ViewChanged(16) and writes
the snapshot. A crash in that window leaves snapshot 15 / vote log 16.

A Timeout(16) instead of the Round-1 vote was already safe: E7a
(`timed_out_in(15)`, since 15 <= last timeout view 16) withholds the vote.

Audit: `/data/n42-build/audit-notes/n42-26-restart-commitvote-safety-20261209.md`.

## Change (AM48 1.5a and 5a', ruled by n42-52)

`crates/n42-consensus/src/protocol/round.rs`:

- `may_commit_vote_in(v)` also requires `v >= last_voted_view`.
- `may_vote_in(v)` also requires `v > last_commit_voted_view` (the Round-1
  side of the same stale restart: snapshot view 15, vote log R2 in 16).
- `record_vote` / `record_commit_vote` take the maximum, so the in-memory
  watermarks never decrease even where a release build skips the guard's
  debug assertion (5a').

So a Round-1 vote in `v` needs `v` above lvv, lcvv and the E7a timeout view
(`timed_out_in(v)` is `v <= last_timeout_view`); a CommitVote in `v` needs
`v >= lvv`, `v > lcvv` and `v` above the timeout view.

Why no honest vote is refused: a vote of either phase is cast only in the
current view, and views never go down, so live both watermarks are at most
the current view. `>=` keeps the honest order R1 then R2 in one view, and a
CommitVote in a view with no Round-1 vote of this node stays allowed. One
behaviour change: a late Round-1 vote in a view where the node already
cast its CommitVote is no longer signed; the view's QC already exists, so
this costs nothing.

Considered and left out: restart view = max(snapshot view, last voted view,
...). It is not needed to close this hole, it moves the view without a
certificate, and it interacts with the AM42 start entry and the view-entry
record; it belongs to AM48 5b (main only) and its own review. The proposal
gate (`may_propose`) checks `view <= last_voted_view` but not the R2
watermark; a leader's reservation writes the R1 watermark first, so the gap
is not reachable, and it is left to AM48.

## Watermark audit (5a')

Every writer is monotone: RoundState `record_timeout`, `raise_vote_floor`
(max), `record_vote`, `record_commit_vote` (max since this change);
`from_snapshot` is called once at start with max(snapshot, vote log) for
lvv/lcvv (main.rs restore) and the timeout view / floor raised after it;
`FileVoteLog::record_at` never writes a lower value (the AM43 "unknown"
sentinel `u64::MAX` is the only replaceable value); the snapshot stores the
engine's values; the pre-v5 snapshot migration raises lcvv to lvv;
`plan_vote_floor` takes max(operator floor, stored floor).

## Tests

- `round.rs`: `vote_watermark_table` (16 rows: restored view, lvv, lcvv,
  timeout view, incoming phase -> signs or not), `honest_commit_votes_stay_allowed`,
  `vote_watermarks_never_decrease`.
- `crates/n42-consensus-service/src/orchestrator/tests/r2_after_r1_restart.rs`
  (real save path, real `FileVoteLog`, the main.rs restore calls):
  - the 16 variants (R1 vote or Timeout in 16; R1 in 15 or not; B imported
    before or after the PrepareQC; with or without the AM42 start entry): no
    CommitVote(15);
  - the no-disk-fault crash window: no CommitVote(15);
  - vote log R2 in 16, snapshot 15: no Round-1 vote in 15 or 16 and no
    CommitVote in 15 (control with R2 at 14: R1 in 15 and 16, R2 in 15);
  - honest controls: R1 then R2 in 15 gives CommitVote(15); R2 with no R1 in
    the view is still signed.

Mutations: R2 guard removed -> both R2 restart tests and the table fail;
`>` instead of `>=` -> the same-view control, the honest test and the table
fail; R1 guard removed -> the R1 restart test (`[15, 16]` signed) and the
table fail.

## Status

Three commits: both guards with the round.rs table (applies cleanly to the cutover pin 104df49c),
the 5a' monotone record setters (main only), the restart tests. Next: review, local CI, sha to
n42-52; a replacement pin = 104df49c + the guard commit only.
