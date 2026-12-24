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
- **The first commits are placed on genesis.** While genesis is C, a verified commit
  is placed once its headers lead down to genesis and through every lower waiting one;
  until then it waits, and it is the durable lock, so a start knows it again. One of
  them that a higher one's headers pass by is the fork. On an imported chain the headers
  end above genesis: the first commit is placed on the lowest block that the stored chain
  names, and an old commit that cannot be compared does not hold it back.
- **The highest source that verifies at this start is C** (one above the marker, or
  above what stands for it, without a header here is compared first, see below): marker,
  snapshot commit, lock in the commit domain, CP1 anchor, and the CommitQCs in the stored headers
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
  it names is not here. A lower one is a fork alarm at once when it names a second block
  in the view of a commit or a lock held here. Any other lower one is looked for on
  the known commit's chain, and on the committed head's while the known one's header is
  missing. It holds no vote, and its signature is checked only when it is not there: a catch-up over 1,000 blocks with the
  tip's commit known checks none and writes the marker once.
- **While running** a CommitQC in a Timeout, a TC, a proposal, a late Decide or a
  header counts as well, also below the lock: each verified certificate is tried once as a commit
  (the last 64 are remembered), so a repeated one costs no signature check.
- **A refusal by the anchor's recorded height** holds nothing, asks for the header, and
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
- **Without a marker file** the sources are measured against the highest commit that the
  stored chain shows, when that chain has the anchor too or there is none; else against
  the anchor; else genesis, where the start rule holds. A commit that the stored chain
  shows is written as the marker before anything is signed. On another chain than the
  anchor it is the fork: nothing is written as the marker and nothing signed. With none
  of these the highest verified commit counts, once its header is here; until then no commit
  is known, nothing but Timeouts is signed, an ERROR line names that header and the tick
  asks for it. A source above the base is C at once only when its headers lead
  down to the base in one turn (1024); else it waits, the walk goes on from where it
  stopped, and the marker is written when it is through.
- **With no source that can be read** a verified commit is C only when its own header is
  here and the headers lead from it down to the lowest block that the stored chain names
  too, or to genesis while the store is empty; the lock's rule holds beside it. Until then
  it waits and is asked for, and the marker file does not change. A start beside such a
  source takes no commit of its own files as C either, unless the stored chain or the
  anchor shows it: they wait to be placed in the same way.
- **A failed read of the store head** is a wait; the marker stays.
- **Fetch.** The first unknown block between a held vote and C is asked for by
  hash, from one peer in turn (`fetch_committed_head_gap`); see the follow-up.

## Does the first header after CP1 carry the anchor?

No, not one built here. The header takes `last_committed_qc`; adopting the anchor
raises the lock and the view and leaves `last_committed_qc` alone. So the header
walk does not find it, and the anchor has to be offered.

## Commits that wait for their links

A verified commit whose place is not known yet is kept (`hold_pending`). A block gets the
vote when its way down meets that commit and goes on to the committed head, or to genesis,
without a gap; the committed head's own header need not be here for that, its child names
it. A gap above the committed head holds the vote also when a lower waiting commit became
the head meanwhile. While a link on that way is missing the vote waits, also for a block on
the lock's block: a Round-1 certificate of a higher view does not show that the commit is
on its chain. The commit's header and the missing one are asked for. When the way is
through and the commit is not on it, no vote, no commit vote and no proposal goes: one ERROR line a minute says so, and the headers decide. A way longer than one
turn waits and goes on; it is kept, so the next block's costs a few lookups. The lower
waiting commits above the committed head are looked for from the highest one down, on
the same way: one that is passed by holds the votes until it is decided, and so does a
missing link on the way to it. In the lock's own view the commit
names the lock's block, or it is the fork alarm at once, with or without its header
and whichever of the two came first. It is forgotten only when it
is shown to be C or an ancestor of C, never by its view or height: one on C's chain
above C stays, also with a lower view. The lower ones are
looked for once the higher one's chain is linked: there, forgotten; another block at
that height or in that view, the fork alarm. A CommitQC names no height, so when the
chain under a voted block or a lock is linked and a lower commit's own header is missing,
votes wait and the header is asked for, and any other missing below it down to the
committed head's height; the flag comes with them. Under a higher commit the flag comes at
once. The list holds 1024. A full one loses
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

What waits is on disk too, in `waiting_commits.bin` (see below). A PrepareQC whose block
is not durable here is in the entry record and never in the lock file: the next start holds
the lock of its last CommitVote, withholds that certificate and asks for its block at once.
A commit that came by a Decide is different: beside a marker file it is the durable lock
also without its block, and the next start compares it as a waiting commit and asks for its
header. Any other waiting commit is known after a start from that file, but for the known
rest further down.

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
  names that block first (while a commit waits above it, in turn with the first unknown
  one below that commit), then the first unknown one between C and the held vote's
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
after the marks, and only once the headers place it on the committed head's chain. Until
then it is the lock on disk, and a start in between abstains again. Every collected floor and the floor written at the end also cover the
highest commit that the rule knows and the engine has not entered yet. A floor that is
given up there and collected again needs the snapshot on disk in the same way.

A snapshot of view 1 is no trace of taking part (`StoredViews::reached`), and the
CP1 anchor is adopted by the lock, not by the snapshot. A leader that restarts in
view 1 does not propose there again: the proposal floor is the snapshot's view.

## After a found fork nothing is signed

`signs_nothing` (abstaining, or a found fork) is asked at every place that signs, and
`sign_consensus_message` refuses once more. So Timeouts, their repeats and answers, the
rejoin announcement and NewViews stop as votes and proposals do, for a flag found while
running and for one loaded at the start. An idle loop as for the deferred-execution
halt was not taken: the member goes on receiving, enters views by the others'
certificates, serves blocks and answers queries.

One ERROR line says it, when the fork is found and at a start. A flag that could not be
written is tried again every second, on the re-check tick too, with an ERROR line a
minute. A temporary file of the flag counts as the flag at a start. Moving the flag does
not lift the halt: the evidence file halts too.

Every verified certificate is noted for the rule before it moves the view, so what
waits for the new view is replayed after the rule was asked.

The header of the highest waiting commit is no longer the only one asked for: the
others that are missing get every other request (`in_turn`). Steps of the golden ratio
choose, since a plain alternation would go in step with the turns of the peers, and
half of them would never be asked for one of the headers.

A restored lock that does not verify ends also with a verified certificate of its own
view: for its block, or a commit.

## A commit is placed before it is carried out

A Decide and the own CommitQC first ask the rule (`commit_is_no_commit`). On another
chain than the committed head's, or once a fork was found, only the view and its entry
record move: lock, durable lock, marker, last commit and staged validator changes stay,
no Decide is sent and the node is not told of a commit. The lock stays for good after a
found fork (`RoundState::keep_lock`), by whatever message a higher certificate comes.

A commit whose relation is not known yet goes on as before, so that its block is
fetched. Every forkchoice update asks again when the block is executed
(`block_on_committed_chain`): commit, background and sync import, serial and range
catch-up, journal replay. A block not placed is kept as a side block; the commit is
finalized on the re-check tick once it is placed. A start source below the committed head is
compared on the side and holds neither votes nor the head. Nothing on disk says that it was
compared: each start walks to the anchor again, 1024 headers a turn. If it turns out to be
another chain, the ERROR line names the lock and the last commit held then.

A commit whose headers lead down to the committed head is compared with the waiting
ones of lower views too (`stands_beside`): one that is not met on that way is on another
chain, its header here or not, and the member halts and names both. While a header below
the higher one is missing, votes on it wait, and that header and the lower one's own are
asked for in turn. Either may show the fork; the vote waits until both are here.

A waiting commit of a lower view than the committed head's holds nothing, the anchor of the
start included: it is an ancestor, or the fork lies behind the head already. It is kept,
asked for and compared by hash. A view here is always the certificate's, never the
header's: a leader may propose its locked block again in a later view, so a certificate can
be of a higher view than its block's header, and than the header of a child. Of two commits
the one of the higher view stands on the other. So the commit's own header is not needed
where the headers below the head are here down to a commit whose certificate is of a still
lower view, or to genesis: its hash is among them, or it is the fork (`is_among`). Headers
that end higher say nothing, whatever their views; it stays kept. One of a lower view that
stands higher than a newer commit does not hold that one back: it is not on its way, so
the marker does not pass it. It is named, its missing links are asked for, and its headers
decide.

A start source below the committed head that is found on its chain counts as such a lower
commit too, with the view of its own certificate. When a lower commit is placed after a
search has gone past it, that search is through where it is: the headers above were all
compared, so none is walked again, however many old commits come.

A certificate of a higher view for a block that is not above a verified commit is the
fork (`not_above`). Three things show it: both headers are here and the block stands no
higher than the commit, or one higher on another parent; or the block has a commit of its
own below the commit's view too, with no header needed. Links between the two are not
needed. Only a block's own verified commits are compared, the lowest and the highest view
of each. This also holds for a commit above the committed head on its chain, which was
kept before. If the later certificate is of Round 1 the node goes on: one ERROR line a
minute names both, and no block beside the commit gets a vote.

A verified commit that comes by any road is the lock on disk at once, also above the view;
votes, commit votes and proposals wait while that write fails, Timeouts do not. While the
lock on disk is above the view no snapshot is written; the next tick enters the view.
This needs a committed head from any source (marker, snapshot, lock, anchor, headers) or
genesis. The next start compares the lock file with it: where no marker file names it, it is
written as the marker first (see below), and while that fails the lock file stays. With no
commit known at all the lock file and the votes stay as they were.

A marker write that fails stops votes and proposals until a restart, as before, also when a
later write succeeds. An ERROR line says so with the write error, and again once a minute.

A found fork is written to `fork-evidence.json` first and to the flag after it, with both
certificates in each, and the lower one too where a block has two. A start with either halts, also when it cannot be parsed; evidence
that is in the flag only is put into its file. A read that fails refuses the start.

While the committed head's own header is missing, a waiting commit counts as passed by only
when the walk that looks for it ends at that missing header. A walk under way, or one that
ends at another missing header, decides nothing.

A lock of a higher view whose block stands lower than the commit, and beside its chain, is
no recorded fork: its headers do not reach the commit's height. An ERROR line names both and
nothing is signed until a higher certificate takes its place.

An older commit may move the marker while the highest known one has no header here. The
known one stays in the list, whatever else comes, and its header is asked for. Each
commit and each forkchoice update is preceded by a look at the waiting ones, whatever
the interval between two looks (`decide_now`), so it is compared first. On another chain
the halt names it and the marker; the marker is not taken back.

A start does the same: a verified commit on disk above the marker without a header here
is compared before anything above it. The committed head is the highest source with a
header below that one, and never one below the marker. The others wait as any verified
commit does. Each is named and the missing header is asked for, so a block on the marker
that does not lead through it gets no vote, with the marker's own header here or not. A
marker without its header stays known beside a later commit in the same way, also after
the next commit and another start.

Which certificate says what: two verified commits on two chains are the fork, whatever
their views; so are two verified certificates of one view for two blocks, and a verified
certificate of a higher view than a commit whose headers lead past it. While the commit
has no header here and the higher certificate is a Round-1 one, the member votes no more
on that side and writes the ERROR line; the halt comes with the commit's header. A
Round-1 certificate of a lower view than the commit's, for a block beside it, is ordinary
as the entry certificate, the lock or in the snapshot. A proposal alone halts nothing.

Marker and lock move when the header places a commit; the last commit's forkchoice update
waits for the block. A start between the two has the marker above the execution head: it
goes on and asks for the block, a child gets no vote before the block is here, and the
head moves to it as soon as it is executed.

The waiting commits are also in a file of their own, `waiting_commits.bin` beside the
marker: `"N42W" | blake3 | bincode(Vec<CommitQC>)`. While any waits it holds the lowest and
the highest certificate of each and of the committed head, and the start's lower sources
that are still being compared. It is written when they change, before the lock file takes
another commit; when nothing waits any more it holds an empty list. A start verifies each
certificate again and places it as any waiting commit: none becomes the committed head from
the file alone. The file is evidence, not a record of signatures: missing or empty is an
ordinary start, one that cannot be read is an ERROR line and the start goes on, and a failed
write holds no vote and is tried again. After a found fork it stays as it is. An unread file
is never overwritten: when a commit waits it is read once more, and what it holds then waits
too. If that fails it is renamed to `waiting_commits.bin.unread` first, and while the rename
fails nothing is written. Each certificate that does not verify is a WARN line.

Nothing is written while every commit has its header when it comes. A commit before its
header costs two writes, in and out. Far behind, each new commit writes the whole list: some
600 KB at the bound of 1024, by calculation, not measured.

Without a marker file, or with one of a lower view (a stop between lock and marker), the
committed head's own certificate is written as the marker before the lock file takes a later
certificate, a Round-1 lock included, and also when the later commit is the lock already
(`committed_head_on_disk`); so the next start has both to compare.
While that write fails the lock file stays and votes wait, with an ERROR line once a minute;
they go on with the first write that succeeds. A marker file that cannot be read is left
alone. Once the marker was seen or written it is not read again until the committed head is
above it.

Known rest: a commit over the bound of the waiting list (1024), or one that came while the
file could not be written and that lost its place in the lock file, is not known after a
restart. It counts again when it comes again, and is compared then. The committed head's
lower certificate is on disk only while something waits: when it came after the marker, and
then a stop, a commit between the two that comes without a header is not found at once, only
with its header.

A start offers the commit of the entry record to the rule before it becomes the lock
(`withhold_restored_certificate`). A conflicting commit that waited for its header is in the
file of the waiting commits, so a start finds that fork again without the flag and the
evidence file too. One that was compared the moment it came is in those two files only.

Before a range batch (at most 32 blocks) is released, the highest commit that a held header
names in it is checked, compared with the known one and written as the marker, and the batch
ends at its block; so the head is never above the marker, and with a found fork nothing of
the batch is executed. A batch without a placed commit is executed and the head follows once
one is placed (`follow_committed_head`), also after a stop between marker and batch. After a
found fork a block that the
execution layer holds as its own does not move the head either, and a block left beside
the head is not named as committed to the peers.

The operators' section is in `runbook-draft-p1-next-version.md` under R10.

## Status

Point 1 and points 1, 2, 3 and 5 of its first amendment are done; the operator step
(point 4) and points 2 to 4 of ruling 60 are not part of this change. The wiring in
`main.rs` is checked as source text and by node runs on a fresh chain: seven members,
two of them frozen at first, all killed in view 1, one started beside an empty vote
log; heights 0 to 61 are alike at all of them. Those runs were before devlog-304.
