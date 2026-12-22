# devlog-287: a vote floor that a killed start never journalled (2026-12-22)

## Problem

`N42_CONSENSUS_VOTE_FLOOR` (or `--consensus.vote-floor`) reaches the vote log late in a start: the vote log is
opened first, reth is launched, and only then is the floor written and fdatasynced, before the engine uses it.
A process killed in between left no trace of the floor. Measured on pin 675a9448 and on main 1b3e2b57 with the
frozen launcher and a throwaway chain:

- journal floor 5000, start with 9000, killed early, plain restart: floor 5000, not refused;
- first start with 1000, killed after `vote_log.bin` was created, plain restart: not refused, abstains. On the pin,
  with four peers running and FLOOR=60, the restarted node took floor 10 from view reports (V14-1) at once.

## Decision

The request is recorded before the vote log is opened, and a start that would leave it behind refuses.

- `vote_floor_request` beside `vote_log.bin`: `N42-VOTE-FLOOR-REQUEST <view>`, written to a temporary file, fsynced,
  renamed, directory synced. Written only when the given floor is above the journal's.
- `begin_vote_floor_request` refuses a start with no floor, or a lower one, while the journal lacks the requested
  floor. The abstaining sentinel counts as no floor. A damaged file refuses every start.
- `finish_vote_floor_request` drops the file after the floor is journalled. A file left by a kill between the two is
  dropped by the next start.
- A mistyped, too high floor is not a trap: nothing was signed under a floor the journal lacks, so the refusal names
  the file to move away; the next start must still give the right floor. A damaged file is handled the same way.
- A floor below CP1's `q + 2` is refused before it is recorded. The largest u64 is refused as a floor: the journal uses
  it for "no floor known". Observers sign nothing and record no request. `n42-init-snapshot` treats the file as state
  of a used directory.

Alternatives: writing the floor when the vote log is opened shortens the window and still leaves a zero log behind;
putting the request in the vote log changes a format the pin reads. Older clients ignore the new file.

Also fixed, older than this change: the CP1 bound (`q + 2`) held only for a missing journal. A CP1 start that abstained
and stopped before a view-report floor left a journal without a floor, and the next start could journal a floor below
`q + 2`. Such a journal is now bound like a missing one.

## Limits

A kill before the request is written still leaves no trace, so the operator rule stays: plain-restart only after this
start's own `AM43: effective vote floor <FLOOR>` line. The pin does not have this change.

## Verification

Unit tests: both kill points on a first start and on an existing journal, lower floors refused with the journal
unchanged, a request already journalled, the sentinel, damaged files, and the order in `main.rs`. Kill test of the
binary with the frozen launcher: request on disk, SIGKILL, plain restart refused, lower refloor refused, the same
floor accepted, later plain restart keeps it.
