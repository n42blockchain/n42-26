# devlog-294: no view report without a vote record (2026-12-22)

## The gap

V14-1: a member that lost its vote record takes its vote floor from the signed view reports of 2f+1 other members. The proof
(devlog-292) needs every honest report to cover all views the reporter's key signed in. This node checked that against its vote record
only. After a lost record that record is empty, so the member answered with whatever certificate it held.

Two keys that lose their record one after the other, plus one liar, then reach a second Round-1 vote in one view. With n = 4, tenure 8:

1. Members 0 and 1 vote for block A in view 16, entered by TC(9). With the liar that is a quorum.
2. Member 0 loses its record. It abstains, or it has a floor again, from the reports or from its operator.
3. Member 1 loses its record and asks. Member 0 answers with an old certificate: a reported TC is counted for the floor, but only its high QC
   is adopted. Member 3 never saw the TC, the liar says what it likes. Member 1's floor is 8.
4. Member 1 votes for block B in view 16.

The tests of the first commit show this on the code before the rule: for TC(9) and view 16, for TC(16) with QC(8) and view 24, each with
member 0 floored and still abstaining, and for the two shared vectors (`without_the_rule`).

## The rule

An honest reporter's report covers every view its KEY may have signed in.

- S is the highest of the vote record, the view reserved for the member's own proposal and the vote floor (`view_report_watermark`), taken at
  every answer. The reserved view counts because its block may be sealed and released before the self-vote. A member with a floor, from its operator or from reports,
  sends no report until a durable certificate has `enter() >= S`.
- An abstaining member (no record, no floor) sends no report.
- Until then a member that lost its record counts as faulty. The asking member needs 2f+1 reports from the 3f others, so it gets no floor as soon
  as f OTHERS are silent (n = 4: one, n = 7: two), f+1 members counting itself. Then only an operator floor helps.
- After a safety halt (two conflicting commits proven) a member sends no report, also after a restart; see below.
- A brand-new chain starts by an explicit statement, never by abstaining members that answer each other.

An ordinary stall silences nobody: a member entered its view by a certificate with `enter()` at or above it, which covers its Timeouts there.

Votes, proposals, the floor itself and the wire format do not change. On disk only the marker of the next section is new. The certificates
served by `/rpc/view_cert` make no statement about what the server signed; they change only after a safety halt.

## A brand-new chain

The statement already exists: `--consensus.vote-floor 0` (or `N42_CONSENSUS_VOTE_FLOOR=0`) on every member. Such a member votes and answers
from view 1. So rule (4) needed no new switch, only a text: while a member abstains it logs, after the line shared with the other clients and
at most once a minute, what it waits for and the two ways out (a floor above everything the key signed; or floor 0 everywhere on a new chain).

The statement is durable. The floor field cannot hold it (0 is "no floor"), and an all-zero log is no record: members started with floor 0 and
stopped before their first signature would all abstain at the next start without the flag, and wait forever. So on a Profile-1 validator
floor 0 also writes the marker `N42NEWK1` into bytes 32..40 of a vote log that is still all zero (`record_new_key`), the field of the
journal-open marker of plan `None`. `classify_journal` then reads the log as a record of a key that signed nothing.

- The marker exists only while the log is empty. The first vote, CommitVote, Timeout or floor above 0 replaces the file by an ordinary 32-byte log
  that holds this record: temporary file, fsync, rename, fsync of the directory, and only then the message is sent. A crash leaves the marked empty
  log or the full record. The open handle moves to the new file with the rename; if the directory sync fails, the record is refused and the
  next one syncs the directory first.
- The vote log is the only file that holds an abstention, so it is the only one to clear. The marker is lost with it: an absent, empty or
  unmarked all-zero log is still no record.
- A marked empty log can be an old copy, put back after the key voted. So it is held against the stored views at every start. With a stored
  block or certificate beside it, it counts as no record: without a floor the member abstains, and a floor is checked as below. Otherwise the member
  starts, but does not vote up to the view it entered; a member that is really new loses that view only.
- Beside a snapshot that records votes it counts as no record too (`journal_beside_snapshot`).
- A marker cut off by a crash is refused, and the error says what to do.
- A process killed before the floor is journalled leaves nothing: start it with floor 0 again.

How chains start today:

| Start | Before | Now |
|---|---|---|
| Not Profile 1 (`scripts/testnet.sh`, the e2e scenarios, Hive), or a single validator | votes without a floor | the same |
| Profile 1, floor 0 or 1 given at the first start | votes | the same |
| Profile 1, no floor, no record, all members new | all abstain, answer each other, floor 8 at tenure 8 | all wait and say why |
| Any chain with a record | votes by its record | the same |

Callers to change: the local fleet scripts under `/data/n42-build/perf/n42-26` that start a fresh Profile-1 chain with `p1.sh start <i>` and no
floor (`p1restart/{vbf-honest,gate-flood,allow-cell,allow-sweep}.sh`, `p1fresh/cp1-cell.sh`, each when its member directories are new). They
need `p1.sh start <i> 0` at the first start. They were not changed here. A single wiped member that joins a running fleet needs no floor.

## Floor 0 only once: the floor against the stored views

"Floor 0" says that no key of the chain ever signed. A start script that keeps it says so again after the record is lost. So a start without a
vote record refuses an operator floor that is not above the highest view stored by this node (`check_stored_views`).

- No record: the vote log is missing, empty or all zero, or it holds only an abstention (`VOTE_FLOOR_UNKNOWN`, also with Timeouts). Otherwise a
  member that started once without a floor could restart with 0. A start with a record is unchanged and reads nothing.
- The error names the highest view found and the least accepted floor (that view + 1). With no trace, floor 0 is accepted.
- Rule 5a: every trace that the member took part counts, for floor 0 too and after an abstention too. So the view that `view_entry.bin` enters
  and the view of the last counted Timeout (`timeout_count.bin`) are bounds as well: the key may have voted there without any block being durable. TC(9)
  at tenure 8 enters 16, so the least floor is 17. View 1 is no trace, every member starts there. A damaged record of the two reads as absent.
- Members of a new chain that waited without a floor and hold a TC are refused floor 0 for the same reason, because their disk looks like that of a
  member that lost its record. The error says it: every member needs the same floor, the highest number that any refusal names.
- A header that is missing, unreadable or without a view refuses every floor.
- The refused floor's `vote_floor_request` is dropped on Profile 1, so the node can start without a floor and abstain. A gov5 H2 participant off
  Profile 1 keeps it, because without a floor that node would vote.
- It runs on Profile 1 and gov5 H2 participants. Native headers carry no view, observers and followers sign nothing.

Views are read from the header's extra data, never from the height. A sibling below the head can name a higher view, and the chain database keeps
canonical headers only, so all durable places count (`bin/n42-node/src/stored_view.rs`):

| Place | What is read |
|---|---|
| chain database | the tip's header; on Profile 1 a header's view is above its parent's, so it is the highest canonical one |
| `native_headers.store` | all headers of the top 1024 heights, siblings included (`top_headers`) |
| `blocks.journal` | every live record: its header's view and the view it was journalled in |
| `consensus_state.json` | views of the lock and of the last CommitQC |
| `locked_qc.bin`, `committed_head.bin` | the QC's view |
| `view_entry.bin` | the QC's view, or the high QC's of a TC; and the view that the certificate enters |
| `timeout_count.bin` | the view of the last counted Timeout |

The traces that rule 5a names: entry certificate, lock and headers are above. The checkpoint (`cp1-anchor.json`) has its own, stricter rule, `q + 2`
(`check_cp1_vote_floor`). A proposal has no file of its own: its reservation is in the vote log, its entry certificate is written before, and its block
is in `native_headers.store` once executed. The snapshot's own view needs no reading: on Profile 1 a snapshot without a vote record refuses every floor.

Not read: the divergence flag (such a node does not vote), `cp1-anchor.json` (its own rule, `q + 2`, stays) and the stored next block of a bundle (at or below q).
A sibling that was only seen on the wire, never executed or voted for, is stored nowhere.

A start from a bundle still works: the init stores headers up to the anchor block, all at or below q, and CP1 asks for at least q + 2.

Scripts that pass a floor again on a restart without a record (read, not changed):

- 26: none passes 0 by itself. `p1.sh` and `m26.sh` (`p1fresh`, `p1restart`, `R18`) pass a floor only as an argument, so `start <i> 0` belongs to the first
  start only; `g3/run-leg.sh` passes 1 at its one start of a fresh chain. The chain-94 launcher `n7-cutover-26.sh` passes the operator's FLOOR.
- rs, for its own binary: `scripts/dropbody-pump/devnet.sh` passes 0 whenever the vote log is empty, which is exactly this case;
  `devnet-fleet.sh`, `profile1-many.sh`, `profile1-round.sh` and `fleet7-env.sh` have a "fresh" marker with the same effect if the marker stays;
  `DEVNET_/P1M_/P1_/F7_VOTE_FLOOR` pass a fixed floor at every start.
- Older one-off run scripts under `/data/n42-build/audit-notes` and `perf/rs` that name floor 0 were listed by search only, not read one by one.

## Upgrade notes for operators

- Only a brand-new Profile-1 chain is affected. A member of a running chain has a record, and its files stay as they are.
- `--consensus.vote-floor 0` belongs to the very first start of a new chain. Remove it from the start script after that start.
- Until its first vote or Timeout such a member has a 40-byte `vote_log.bin` with a marker. Older binaries refuse it: pin 675a9448 with "invalid vote
  log length 40", later ones with "damaged journal-open marker".
- Rollback to an older binary **before** the first vote or Timeout (the file has 40 bytes): stop the member, remove `vote_log.bin`, start the old
  binary with floor 0 again. Only while the file has 40 bytes: it shows that nothing was signed, unless somebody put back an old copy.
- Rollback **after** it (the file has 32 bytes): nothing to do. Start the old binary without the flag, and never remove the file.
- A refused floor names the least accepted one. On a new chain whose members only waited, give every member the same floor, the highest number that
  any of them names. After a clean stop there is a snapshot, and the start refuses every floor: then every member needs a new data directory and floor 0.

## Effect on operators

- `--consensus.vote-floor 0` belongs to the first start of a new chain only; remove it from the start script afterwards.

- One lost record with 2f+1 healthy others: no change, the member collects its floor.
- If fewer than 2f+1 others can answer: the members wait. Before, they answered each other. They need an operator floor.
- Start from a bundle with floor F (the hand-off): all members are floored and none has a certificate that enters F yet, so none answers.
  Voting is not affected. A member that loses its record in that time needs an operator floor; this is ruling 39, now also in the code.
  Once the chain enters F, by a QC or a TC, they answer again. Timeouts of floored and abstaining members count, so views move on.
- After a stop of the whole chain, members that restart with their records answer at once.
- A new chain started by mistake without a floor: stop it and start every member with floor 0, or with the common floor that the refusals
  name once the members hold a TC. If a snapshot was already written (a clean stop writes
  one), the start refuses the floor (devlog-292, F6): the snapshot is there, and what the key signed after it is unknown. A new data directory for
  every member, with floor 0, is the right way out as long as no key ever voted; the error says so. On a chain that has run it is not: there the
  member starts without a floor, or in a new directory with a floor above everything its key signed.
- The start line `view entry journal: unbacked` now also appears for a floor that is not reached yet; its text says so.

## After a halt

Decided for all clients: once two conflicting commits are proven, a member must not answer, because the chain has forked and nobody is helped back
in before the operator has decided. After a halt because its own execution refuses a committed block it may answer.

| Halt | Before this change | Now |
|---|---|---|
| E12, conflicting commit (`profile1_halt.json`), running or restarted | silent, the halted loop drops every event | the same, and the responder itself refuses |
| Divergence flag of the committed head (devlog-283), running or restarted | votes stop, but the member answered | silent |
| E12, own execution refuses a committed block, running or restarted | silent, the halted loop | the same (silence is always allowed) |

In the first two cases `/rpc/view_cert` gives no certificate either (`safety_halted`): it helps a member back in just as well. Both last until an
operator removes the file.

## Considered

- The requester enters the view of a reported TC, so that member 0 would hold it: it closes one case only, not an operator floor and not an
  abstaining member, and it changes how views are entered.
- Reporting the floor itself: a wire change for three clients, and a floor is no certificate that others can check.
- A separate "new chain" switch: a second name for floor 0, with the same trust in the operator.
- Accepting a round of abstaining members when all show genesis: a chain whose members all lost their record looks the same.

## Tests

`orchestrator/tests/v14_view_report.rs`: the example in four forms, turned around, up to the point where the chain passes member 0's floor and member 1
gets its own; an operator floor through a restart, the entry at the floor and a restart after a Timeout; a new chain with and without the
statement, and restarted before its first signature (one member and all of them); a stall in view 16 with three Timeouts each, where the wiped member
gets floor 24 from the other three; a new chain that waited until TC(9) and starts with one common floor 17; an old copy of the marked log put back
after a vote. `v14_view_report/lost_records.rs` runs the shared vectors, third version, four cases
(`crates/n42-network/tests/fixtures/v14-lost-records/lost-records.json`, sha256 `25ca59c4...`) step by step. `v14_view_report/halts.rs` and
`committed_head_engine.rs` cover the halts, `propose_gate.rs` the reserved view.

The stored views: `persistence.rs` (refusal, least floor, unreadable header, abstention, record unchanged, the request file), `stored_view.rs` (each place
by itself, a losing sibling with the highest view, bad headers), `native_header_store.rs` (`top_headers`) and `init_snapshot_tests.rs` (two real bundle
datadirs).

## State

Coded on fix/view-report-no-record, not merged. No fleet run and no run of the real binary was made for this change.

## Open points

- The rule holds only for clients that have it. The pins of all three clients still answer without a record, so for them rulings 30 and 39 stay
  the protection.
- The stored views find a wrong floor, they do not prove a right one: the key may have signed above every stored block, and a new data directory
  stores nothing.
- `top_headers` reads every frame header of the store. It runs only for a floor without a record; its time on a store of millions of headers was
  not measured.
- An older vote log put back by hand looks like a full record.
- A key that voted in view 1 and lost only its log is not caught by floor 0, because a view-1 entry is no trace (rule 5a).
- If everything is lost together, nothing on disk contradicts floor 0. Only the operator rule helps: remove the flag after the first start.
- The report still carries one certificate, so a collected lock can be below the reporter's lock (ruling 30, devlog-292).
