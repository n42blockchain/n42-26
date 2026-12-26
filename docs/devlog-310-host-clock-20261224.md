# devlog-310: a line that names the host's clock

A Profile-1 block whose time is more than two seconds ahead of the local clock
is refused on every live road, with a general line for each block and road. An
operator could not tell from it that the clock of the host is wrong.

- One WARN in a view says so, for the block that the verified proposal of the
  current view names: view, hash, header time, how far it was ahead in ms, the
  bound, and "check this host's clock". Counter:
  `n42_profile1_early_proposals_total`.
- The refusal is remembered by hash until a proposal names the block (64
  places). Only a block whose header passed every other check, the leader's seal
  included, is remembered.
- The network layer drops a gossiped block that is ahead of the clock before
  the service sees it. The proposal then names a block that is not here, the
  service fetches it, and the refusal of the fetched copy gives the line.

Bounds and refusals are unchanged.

## A proposed block that came too early

A member whose clock is behind refused the proposed block and did not look at it
again: the body counted as delivered, so it was not asked for a second time, and
the staged copy ran only with the next block. The member cast no vote in the
view. Now the block of the current view's verified proposal is looked at again
once `time <= floor(now) + 2` holds by the member's own clock: the staged body is
taken up, or a new fetch is sent when it is gone. There is one such block at a
time, and it is dropped with its view.

Ten blocks in a row on the 8 s grid, by how far the clock stays behind and when
the block comes after its time T (votes cast, and how long after the arrival):

| behind | arrival | before | now |
|---|---|---|---|
| 2.5 s | T + 0.1 s | none | 10, 0.4 s later |
| 2.5 s | T + 1.0 s | 10, at once | 10, at once |
| 3 s | T + 0.1 s | none | 10, 0.9 s later |
| 3 s | T + 1.0 s | 10, at once | 10, at once |
| 5 s | T + 0.1 s | none | 10, 2.9 s later |
| 5 s | T + 1.0 s | none | 10, 2.0 s later |

When the early block was staged by the reverse walk, above a parent that was
missing too, it is imported with its parent and without a clock (2026-12-26). The
engine then votes before the time of the block. That vote is on record, and the
engine casts no other in the view, so it is now kept and leaves once the time has
come. It does not leave after this member's own Timeout for the view, after the
view was left, or when the committed-head rule refuses the block by then; while that
rule has no answer yet, the vote is looked at again every two seconds. After a
restart it is gone, and the vote record allows no other for the view. One vote
leaves whether the body came before the proposal or after it (test
`an_early_block_above_a_missing_parent`).

## A line for every own signature

`own signature kind=<proposal|vote|commit_vote|timeout|new_view|seal> view=<n>
block=<0x..|none>`, at INFO, target `n42::cl::signature`. It is written once the
record the signature needs is on disk and the signature exists, before the
message leaves. The leader's own two votes have their line as well. The same
message signed again, a repeated Timeout, gives no second line in the process.

- All consensus signatures of the engine go through one function, which now takes
  what the signature is for and writes the line. The seal is made elsewhere and
  writes its own line there.
- The answer to a view report is signed too and has no line: it is no vote.
- A test holds the list of all places outside tests that sign; a new one turns it
  red until it is added.
- Cost on the block path: a leader writes four lines for a block, a follower two.
