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

- S is the higher of the vote record and the vote floor (`view_report_watermark`). A member with a floor, from its operator or from reports,
  sends no report until a durable certificate has `enter() >= S`.
- An abstaining member (no record, no floor) sends no report.
- Until then a member that lost its record counts as faulty. With more than f such members, liars included, only an operator floor helps.
- A brand-new chain starts by an explicit statement, never by abstaining members that answer each other.

Votes, proposals, the floor itself, the wire format and the files on disk do not change. The certificates served by `/rpc/view_cert` do not
change either: they make no statement about what the server signed.

## A brand-new chain

The statement already exists: `--consensus.vote-floor 0` (or `N42_CONSENSUS_VOTE_FLOOR=0`) on every member. Such a member votes and answers
from view 1. So rule (4) needed no new switch, only a text: while a member abstains it logs, after the line shared with the other clients and
at most once a minute, what it waits for and the two ways out (a floor above everything the key signed; or floor 0 everywhere on a new chain).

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

## Effect on operators

- One lost record (up to f, with the other 2f+1 healthy): no change, the member collects its floor.
- More at the same time than leave 2f+1 answering: the members wait. Before, they answered each other. They need an operator floor.
- Start from a bundle with floor F (the hand-off): all members are floored and none has a certificate that enters F yet, so none answers.
  Voting is not affected. A member that loses its record in that time needs an operator floor; this is ruling 39, now also in the code.
  Once the chain enters F, by a QC or a TC, they answer again. Timeouts of floored and abstaining members count, so views move on.
- After a stop of the whole chain, members that restart with their records answer at once.
- A new chain started by mistake without a floor: stop it and start every member with floor 0. If a snapshot was already written (a clean stop writes
  one), the start refuses the floor (devlog-292, F6) and the member needs a new data directory.
- The start line `view entry journal: unbacked` now also appears for a floor that is not reached yet; its text says so.

## Considered

- The requester enters the view of a reported TC, so that member 0 would hold it: it closes one case only, not an operator floor and not an
  abstaining member, and it changes how views are entered.
- Reporting the floor itself: a wire change for three clients, and a floor is no certificate that others can check.
- A separate "new chain" switch: a second name for floor 0, with the same trust in the operator.
- Accepting a round of abstaining members when all show genesis: a chain whose members all lost their record looks the same.

## Tests

`orchestrator/tests/v14_view_report.rs`: the example in four forms, turned around, up to the point where the chain passes member 0's floor and member 1
gets its own; an operator floor through a restart, the entry at the floor and a restart after a Timeout; a new chain with and without the
statement. `v14_view_report/lost_records.rs` runs the shared vectors
(`crates/n42-network/tests/fixtures/v14-lost-records/lost-records.json`, sha256 `2219c0e4...`) step by step.

## State

Coded on fix/view-report-no-record, not merged. No fleet run and no run of the real binary was made for this change.

## Open points

- The rule holds only for clients that have it. The pins of all three clients still answer without a record, so for them rulings 30 and 39 stay
  the protection.
- The operator's statement cannot be checked: floor 0 for a key that signed before opens the gap again. A fleet script that passes floor 0 at
  every start does so when a vote log is lost without a snapshot beside it.
- An older vote log put back by hand looks like a full record.
- The report still carries one certificate, so a collected lock can be below the reporter's lock (ruling 30, devlog-292).
