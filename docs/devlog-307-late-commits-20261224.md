# devlog-307: a verified CommitQC commits, whatever road brings it

Date: 2026-12-24. Builds on the committed-head rule of devlog-305.

## Decision

A verified CommitQC commits its block and the ancestors, whatever message, header, file or
peer brings it and whatever view this node is in. Until its headers place it on the
committed head's chain it is in the file of the waiting commits (`waiting_commits.bin`,
devlog-305), so a start knows it too. No road ends anywhere else.

## How

- A commit that is placed on C is kept until the event ends (`late_commits`), then
  `commit_late` raises the last commit and sends `EngineOutput::CommittedLate`. Several
  go out lowest first. One that a commit of the same event covers is not sent. An
  ancestor without a CommitQC of its own is committed with its descendant, as for any
  commit.
- It runs at the end of every entry point (an event, the calls behind
  `with_restore_recheck`, an offered certificate, the re-check tick) and never inside
  a Decide, whose own commit comes first.
- Nothing is signed for it. The view, the phase and the view timer stay; the timeout
  count ends only by a commit of the present view. When the Decide of that view comes
  later, it moves the view as always and tells no second commit; the same holds for
  the leader's own CommitQC.
- The last commit is never above the lock in memory: a commit above the view waits until
  the node has entered on it. The lock on disk is the commit at once (devlog-305). A full
  output channel keeps the commit for the next event.
- **Placed by the header, carried out with the block.** A commit is placed once its
  header stands, by verified hash links, on the committed head's chain. The votes and the
  marker follow at once, as for a Decide and the own CommitQC, so a commit beside it is
  the fork alarm from then on, after a restart too. The last commit, `CommittedLate` and
  with it the forkchoice, the finalized block and the RPC wait until the block was imported
  in this run or is durable in the journal or the execution layer (`block_is_here`). When
  it is here, the rule is asked once more (`on_committed_chain`) before anything moves, and
  again before the forkchoice, as for every commit.
- Many commits may wait while a member follows headers. When many are placed in one turn,
  the file of the waiting commits is written once, after the last of them, and one look at
  the headers, for the highest, lets all of them go. An event that can commit none walks no
  headers and asks the execution layer for one block: they are one chain, so above a
  missing block all are missing, and below an imported one all are here. A full output
  channel ends the turn at the first commit that finds no place.
- At or below C on its chain nothing changes. On another chain it is the found fork of
  devlog-305: nothing is signed any more, and no commit that was still waiting goes out.
- A block or header that is missing is asked for by hash at once: a commit that
  begins to wait moves the re-check tick to now. Two such turns are at least 50 ms
  apart, however many certificates come, and the 200 ms tick repeats the request at
  the next peer. A placed commit whose block alone is missing is asked for in the same
  way, but not while a range catch-up is running, which brings it. When a header is missing
  too, each has about half of the requests: nobody may have the header, for example that
  of an old start source. After a found fork neither is asked for.
- A range reply's verified CommitQC is offered when the reply comes, not when its batch is
  executed; so is that of a sync reply that an abstaining member looks at.
  Certificates in a reply's headers for blocks that are not on the chain of its blocks are
  checked and offered as well, up to the first false one: one on another chain is the fork
  alarm.
- A view report outside its round is not counted, but its CommitQC, or the one that its TC
  carries as the high QC, is offered.
- The leader's own CommitQC is known before any output is reserved. With a full output
  channel it is told at a later event or tick, without another commit vote; the Decide goes
  out with the next commit vote, if one comes.
- A commit that a member without one finds below its stored head is sent as well
  (`take_placed`); C moves inside the resolver there, and the engine writes the marker
  for it.

## At a start

The committed head's certificate is committed as well when it is above the last commit
(`Seed::untold`, `with_untold_commit`): the node may have stopped after the marker was
written and before the commit was handled or in the snapshot. It is told once, with its
ancestors, before the journal's replay, so the start goes on as after a snapshot that names
it. It waits for its block, which is asked for at once, and until every source of the start
not above it is compared with it. A source above it that has no place yet holds neither the
marker nor this commit; it is kept in the file and asked for, as any verified commit.

The marker follows the committed head, from whatever source it came, without the block and
never down, but only after that comparison: the old marker is one of the sources. Before a
later lock is written it goes earlier; the sources that are not compared yet are in the file
of the waiting commits then (devlog-305). The commit is not told before the marker names it.
One that the snapshot names was carried out before the stop, and the journal's replay goes
to it whatever the marker's file is like. A marker that is there and cannot be read, or does
not verify, may have held a higher commit: the start's commit does not take its place and
waits for the marker of the next commit. While the marker cannot be written the commit waits
and no commit vote goes; that is tried again, with one ERROR line a minute, and needs no
restart. A diverged or a halted node tells nothing at the start.

## In the service

Both outputs go through `commit_block`. A late one leaves the view's clock, the latency
the pacemaker learns from and the view gauge alone, and takes its height from the header
when its data has left the caches. A block that this node has is ready for the forkchoice at
once. When catch-up has already executed up to it or beyond, only the snapshot and the
certificate that the RPC shows are renewed: the forkchoice does not go back.
`follow_committed_head` leaves the head alone while an output of the engine is not handled
yet, so the commit's own handler, which does more, comes first.

When a late commit's block becomes the head while this node leads the present view, a build
planned for its slot, or for a retry, keeps its time and stamp. With none planned the build
is started as after any commit, because a late commit can be what the build waited for.
After the proposal the propose gate refuses a second build.

## Alternatives

- Sending `BlockCommitted` where C moves: inside a Decide that sends the block twice.
- One output with a flag: every place that builds one would carry it. A second output
  keeps the ordinary path as it is.

## Limits

- It holds where the committed-head rule is on (Profile 1). Other profiles have no
  committed head to place a certificate on.
- A certificate that is neither needed nor verified is not looked at, for example a
  view_cert reply that leads to no later view.
- The file has the bound of the waiting list (1024), and a write of it can fail; the known
  rest is in devlog-305. A placed commit is not in the file: the marker names it. If that
  write fails and the node stops before one succeeds, the commit counts when it comes again.
- The Decide of a commit that was told late sends no second commit, so validator changes
  that it carries do not reach the node; and when a Decide's validator changes are
  refused, its commit can still be told late. Both need a set that changes, and Profile 1
  runs its genesis set in every epoch.
- A start source whose headers nobody has holds the start's own commit back until the marker
  of the next commit stands.
- The CP1 anchor is not told as a commit at a start: the engine takes it as the lock
  and leaves the last commit alone (devlog-305).
- The evidence record, the ring of committed blocks and the block count are not
  written for a late commit that catch-up has executed already.
- The snapshot can name a commit whose output is not handled yet, as for a Decide. The
  next start then hands its block over from the journal or by the next commit.

## Tests

`committed_head_engine/late_commits.rs`: twelve roads for a commit below the lock (a
proposal of this view and a late one; Timeouts of this, the next and an earlier view;
a late Decide; NewView and TC, late and current; a view report; a CommitQC reply), a
header with the commit, a block fetched by hash; the same roads, the Decide, a sync reply and a stored
header with the commit's header missing: in the file, and committed by the next start from
it; order and once; at or below C; forks; the present view's commit; the leader; a full
channel; the lock. For the start: a stop after the marker, with an older snapshot
and with one that names the commit; a commit whose block is missing, while running and
at a start; a commit beside a placed one whose block is missing, by three roads, with and
without a restart; the marker with sources missing or in conflict, one that cannot be read,
one that does not verify and one that cannot be written; the cases that tell nothing. For the
cost: no walk of the headers for commits that wait, the writes and header reads of many
waiting commits. For the fetch: a missing header and a missing block in turn, the running
loop with its next tick far away, many certificates, a running range catch-up. For the
leader: a planned build, none planned, and after the proposal. The way to the execution
layer, and in `range_marker.rs` which of the two handlers moves the head.
