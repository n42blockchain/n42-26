# devlog-305: genesis is a commit, and the highest verified source counts

Date: 2026-12-23. Ruling 60, point 1 (text V5), on top of devlog-283.

## Why

The first blocks of a chain are certified before anything is committed. Votes and
children for them need a rule that holds from block 1 on: genesis is a commit like
any other, and what stands on it by headers may be voted for and built on. A start
and a running member take the same evidence for the committed head: the highest
certificate that verifies, wherever it is found.

## What is checked now

- **Genesis is the commit of height 0.** `Marker::Genesis { hash }` goes through
  the same walk as a committed block: a chain down to it is allowed, one that
  reaches height 0 on another hash is refused, a missing header waits. The
  resolver walks 1024 headers a call and resumes, so the length of the
  uncommitted chain does not matter. A new block does not close genesis.
- **The store head.** Forkchoice also moves to uncommitted blocks (every import,
  a leader's build on its lock), so a head above 0 says nothing by itself. Under
  genesis the headers below it are walked: down to genesis with no CommitQC,
  genesis stays C; a CommitQC that verifies is C; one that does not, or another
  genesis, waits for a verified commit. The walk is resumable as well.
- **Start.** Genesis is C only when there is no marker, no snapshot commit, no
  anchor, and the stored head is genesis or leads down to it without a CommitQC.
- **The highest source that verifies at this start is C**: marker, snapshot commit,
  lock in the commit domain, CP1 anchor, and the CommitQCs in the stored headers
  from the head and from the lock's block down. One that cannot be read or does not
  verify is an ERROR line beside one that does, and no wait. Alone it is not an
  absent one: no commit is known, votes wait, and every connected peer is asked at
  once and every 2 s for its highest CommitQC (`commit_qc/1` with height 0 and no
  hash, a request that exists).
- **A verified CommitQC ends that wait by whatever message it comes**, against the
  lock: (a) above the lock's view, or the lock's own block: taken as the lock, in
  memory at once, on disk before the next CommitVote; (b) below it: when the lock's
  block stands on it by headers. Another block in one view, or another chain, is
  the fork alarm. A missing header is asked for. No walk has a total bound.
- **The CommitQC in the header of an imported or checked block** above the highest
  known one is offered before the votes that wait for that block, also when the block
  it names is not here. A lower one counts only when it names a second block in the view
  of a commit or a lock held here; other lower ones are not placed yet.
- **While running** a CommitQC in a Timeout, a TC, a proposal, a late Decide or a
  header counts as well, also below the lock: each verified certificate is tried once as a commit
  (the last 64 are remembered), so a repeated one costs no signature check.
- **A refusal by the anchor's recorded height** holds votes and asks for the header;
  the divergence flag is written once the header confirms the height.
- **Every other source** is placed against C, 1024 headers a turn, and holds no
  vote. The first turn runs before the first verdict: a check that could not start,
  or stopped at a missing header, gets a turn of its own before every verdict,
  whatever the 100 ms between re-decides. The re-check tick carries the checks on,
  so a quiet chain ends them too. The end is one line: "check of a lower start
  source done" with `source`, `headers` and `result` (`same_chain` or
  `other_chain`). A missing header gives the line "check of a lower start source
  stopped" with `result` `missing_header`, the headers so far and the hash, at once
  and then once a minute; the header is asked for, and the check goes on when it is
  here. `other_chain` records the divergence and stops voting.
- **The CP1 anchor** is offered at every start. The engine still adopts it only
  while its lock is genesis (`start_anchor`). A member that cast its first commit
  vote after an import, saw no commit and restarted has a Round-1 lock, and the
  anchor is the only commit it knows.
- **As a source the anchor needs its chain id, genesis and CommitQC only**
  (`read_committed_anchor`); the binding to the QMDB base and the canonical chain
  stays for `adopt`. When the canonical block at its height is another one, that is
  an ERROR line and the anchor is C: no vote and no proposal goes to the other
  block's chain. It is not recorded as a divergence, since forkchoice also moves to
  uncommitted blocks. A commit on that chain in a stored header is one, also while
  the anchor's own header is missing: the record names its height, and C's ancestor
  there is the anchor's block or proves two chains. The member comes back to the
  anchor's chain by its block journal; without the block there it needs the
  operator, and the line says so.
- **A failed read of the store head** is a wait; the marker stays.
- **Fetch.** The first unknown block between a held vote and C is asked for by
  hash, from one peer in turn (`fetch_committed_head_gap`); see the follow-up.

## Does the first header after CP1 carry the anchor?

No, not one built here. The header takes `last_committed_qc`; adopting the anchor
raises the lock and the view and leaves `last_committed_qc` alone. So the header
walk does not find it, and the anchor has to be offered.

## Commits that wait for their links

A verified commit whose place is not known yet is kept (`hold_pending`). Votes are
held against the highest one only. A block whose way down to the committed head meets
it gets the vote; the commit's own header need not be here for that, its child names
it. While a link on that way is missing, a block shown to extend the lock's block gets
the vote when the lock is above the commit's view; the commit's header is asked for
first. When the way is through and the commit is not on it, no vote, no commit vote and no proposal
goes: one ERROR line a minute says so, and the headers decide. A way longer than one
turn waits and goes on; it is kept, so the next block's costs a few lookups. The lower
waiting commits above the committed head are looked for from the highest one down, on
the same way: one that is passed by holds the votes until it is decided. In the lock's own view the commit
names the lock's block, or it is the fork alarm at once, with or without its header
and whichever of the two came first. It is forgotten only when it
is shown to be C or an ancestor of C, never by its view or height: one on C's chain
above C stays, also with a lower view. The lower ones are
looked for once the higher one's chain is linked: there, forgotten; another block at
that height or in that view, the fork alarm. A CommitQC names no height, so when the
chain is linked and a lower commit's own header is missing, votes wait and the header
is asked for, and any other missing below it down to the committed head's height;
votes wait until these headers decide it, and the flag comes then. The list holds 1024. A full one loses
the entry below the highest with an ERROR line; the lowest, the highest and one that
holds every vote stay.

A re-decide walks 1024 headers for the highest entry and as many for the others
together. The committed head moves only to its own descendants, so a walk goes on
from where it stopped also when the head has moved, and a deep entry is placed on a
running chain too. A commit that becomes the committed head in the event that brings
it is not reported as waiting: the INFO line, the counter
`n42_committed_head_waiting_commits_total` and the gauge
`n42_committed_head_pending_commits` name those that were looked at and found no
place.

The list is in memory only. A PrepareQC whose block is not durable here is in the
entry record and never in the lock file: the next start holds the lock of its last
CommitVote, withholds that certificate and asks for its block at once. A commit that
came by a Decide is different: beside a marker file it is the durable lock also
without its block, and the next start takes it as the committed head and waits for
its header. Any other waiting commit is a source again when a header or a peer shows
it.

## Two certificates in one view

A verified PrepareQC in the lock's view for another block gets no CommitVote; it is
the fork alarm, and the lock file stays as it is. The lock is looked at in memory and
on disk.

## The lock a start reads

A commit and a verified certificate of the same or a later view on two chains, shown
by headers, are the fork alarm; a certificate of an earlier view is not. A lock that
was read from disk is such a certificate only once its signature is checked, so
`restore_restart_view` checks the one in memory and the one on disk, also at or below
the persisted view. One that does not verify gives one ERROR line; it stays the lock,
votes and proposals wait (`unchecked_lock`), and no flag is written on it. The wait ends
when a verified certificate of a higher view becomes the lock. While the header of a
verified lock is missing, only what stands on the lock's block goes; the header is
asked for. With a fixed membership the set of every view is known, so an ordinary
start waits for nothing here.

## Follow-up: the missing block is asked for without a held vote

- C can be a verified commit whose block is not here. `committed_head_missing_link`
  names that block first, then the first unknown one between C and the held vote's
  block, then between C and the lock's block, on which this node builds when it
  leads, then the header a start check stopped at. `fetch_committed_head_gap` asks
  one peer for it by hash when a peer connects and on every re-check tick (200 ms),
  which now runs on every H2-v4 participant and not only while a vote is held.
  Unless C itself is missing, a far gap stays with the range client. The missing
  header may be the stored head's own; this caller alone asks for that one. A walk
  that was gone through is kept, so a tick costs a few lookups. A hash nobody has
  is asked for every 2 s and warned about once a minute.
- A header missing below the stored head at the start: the seed is genesis, the
  resolver waits and names the header to fetch, and the walk goes on when it is
  here. Until then no vote and no proposal leaves.

## Stored formats

`the_stored_formats_are_still_read_and_verified` (marker, snapshot) and
`the_stored_anchor_record_is_still_read_and_verified` hold the bytes as they are
written now, under `testdata/`. A change of format has to keep reading them.

A block asked for with its certified view is noted as named by that certificate, one
found by its child's header as named by its child (devlog-300), so a body that is
here already starts. The vote record and the lock file have fixed bytes under test
too.

## The lock on disk

`record_lock_ext` never lowers the durable lock: with a higher one on disk it
writes nothing, warns and returns success, as the marker writer does. The same view
and block is rewritten (the restore mark needs it), another block in that view is an
error, an unreadable record is replaced after an ERROR line. In the
window at the end of an abstention the commit is on disk as the lock and the vote
floor may fail to be written: the engine still abstains, signs nothing and tries
again. A commit vote in view V locks on the certificate of V, above every commit
of an earlier view, so an honest order does not reach the refusal there; if one
does, the vote leaves with the higher lock on disk.

The start compares the lock with the last CommitVote view only (`restart_lock`).
Timeouts and an operator's vote floor may be above the lock, and before the first
CommitVote there is no lock file: tests with the real files hold that such a member
starts and votes, and that one whose lock file is gone after a CommitVote is refused.
A Profile-1 member is refused then even when the snapshot's lock is high enough
(`refuse_missing_lock_file`), before anything is written. A vote log of 0 bytes, as a
stop between creating and filling it leaves, records nothing: a new directory starts,
beside a snapshot the member abstains, beside a lock file the start is refused.

## The first snapshot

A vote record beside no snapshot refuses the start. A start that finds no snapshot
writes and syncs one after the restart view is set and before the orchestrator runs
(`save_first_snapshot`), so before anything can be signed; a failed write refuses the
start. The
refusal comes before anything is written (`refuse_votes_without_snapshot`), so a
refused directory stays as it was. A record with Timeouts only starts, gets the
snapshot and keeps its floor. An abstaining member signs nothing and writes none at
the start; it writes one before it takes the collected vote floor
(`snapshot_before_vote_floor`), since a commit above the floor ends the abstention and
a vote can follow in the same event. Without the snapshot, or with a vote on record
beside none, no floor is taken. Genesis as the committed head is no commit above a
floor: a member that abstains signs nothing on it, also after a restart.

A commit learned by any way of this change (a late Decide, an answer to the question
for the highest CommitQC, a stored header) ends the abstention only as devlog-304 says:
after the marks. Every collected floor and the floor written at the end also cover the
highest commit that the rule knows and the engine has not entered yet. A floor that is
given up there and collected again needs the snapshot on disk in the same way.

A snapshot of view 1 is no trace of taking part (`StoredViews::reached`), and the
CP1 anchor is adopted by the lock, not by the snapshot. A leader that restarts in
view 1 does not propose there again: the proposal floor is the snapshot's view.

## Status

Point 1 and points 1, 2, 3 and 5 of its first amendment are done; the operator step
(point 4) and points 2 to 4 of ruling 60 are not part of this change. The wiring in
`main.rs` is checked as source text and by node runs on a fresh chain: seven members,
two of them frozen at first, all killed in view 1, one started beside an empty vote
log; heights 0 to 61 are alike at all of them. Those runs were before devlog-304.
