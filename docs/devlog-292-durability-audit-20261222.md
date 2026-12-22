# devlog-292: answers to the durability audit (2026-12-22)

An outside audit of pin 675a9448 asked what a crash or a lost file can do to this node's lock, votes and blocks.
No finding lets a key sign two votes in one view by itself. Several can lose a lock, one can lose a block body.
F2 and F4 are handled by another branch (view-0 justify). This one fixes F1, F3, F5, F6 and F8 on main d7c5e8b5.

## Problems and fixes

- **F8, block journal** (`block_journal.rs`). After a compaction's rename, a failed directory sync left the open handle on
  the deleted old file; later appends were reported durable there. Now the handle follows the rename at once, and nothing
  is appended until the directory sync has worked. Neighbour found on the way: when the journal is emptied and the sync
  after `set_len(0)` fails, the old length was kept, the next append left a hole and the next open cut the file at 0. The
  length is now 0 before the sync. `open` always syncs the directory. The file format is unchanged.
- **F3, conflicting commits.** The halt check compared a commit only with heights seen since the start; it is now seeded from
  the last committed block and up to 64 ancestors. Outputs queued behind a halt are dropped. A failed write of the halt
  evidence is tried again every minute.
- **F3, order of the divergence flag and the durable lock.** On main a commit that conflicts with the committed head could
  become the durable lock without the flag that stops the votes: when the flag write failed, and when the conflict could
  not be decided yet (block missing) and no `committed_head.bin` existed. In the second case a restart took that lock as
  its committed head. Now the lock is not written while the flag is not on disk (the flag write is retried), and an
  undecided commit without a marker file moves the lock only once it is decided.
- **F1, lock from view reports.** The lock adopted from the reports lived in memory only while the floor was journalled. The
  lock is now written before the floor; if either write fails the node goes on abstaining. A report whose QC cannot be
  adopted is not counted. A lock that conflicts with the committed head is refused.
- **F5, lock file without a snapshot.** The start read `locked_qc.bin` and did not use it. It now restores that lock, and the
  restart view verifies it as always.
- **F6, vote log lost beside a snapshot.** See the next section.

## Decision: a lost vote log on Profile 1

The snapshot's view does not bound what the key signed after it, and nothing in the data directory can check an operator
floor. So a voting Profile-1 member with an operator floor is refused; the text sends the operator to a new data directory
with a floor above everything the key signed. Without an operator floor the standard's rule stays (AM43, V14-1): the node
abstains and collects its floor.

"Lost" means one of three things: the file is absent or empty; or the log holds no vote and still carries
`VOTE_FLOOR_UNKNOWN`, whatever the snapshot records; or the log holds no vote and no floor while the snapshot records votes. The
second form closes a two-step way around the refusal: an abstaining start creates a new log with that marker, and a later start
with a floor must still be refused, also when the last snapshot shows no vote, because the key may have voted after it. A
collected floor in the log is accepted.
Outside Profile 1 the operator floor is raised to the snapshot's view instead.

Why the collected floor bounds what this key signed. Let s be the highest view the key signed in. It entered s, or a view above s, by a certificate: QC(c) with c + 1 >= s, or TC(t) with VAT(t) >= s. If it entered by an f+1 join, one of the f+1 signers is correct and was already in a view >= s; take the first correct member that entered any view >= s: it had no such signer before it, so it entered by a QC or a TC. That certificate has 2f+1 signers. Without this key at least 2f of them are among the 3f other members, and 2f+1 of those report, so at least f+1 reporters signed in c (or t), and one of them is correct. A correct member answers only with a certificate that enters at or above every view it signed in (view_reports_backed and the check against signed_watermark in build_view_report). So N0 >= c (or t), and because VAT is monotone and VAT(v) >= v + 1, the floor VAT(N0) >= s. The key votes and proposes only above its floor. Limit, counting the other members only, not the asking one: the bound holds while at most f of them are faulty or have lost their own journal (two at n = 7). The floor also needs 2f+1 answers from the 3f others, so none comes while f others are silent (n = 4: one, n = 7: two); see devlog-294.

Checked against the code:

- Entries: `jump_to_verified_qc` and a Decide enter `qc.view + 1`; `tc_entry` enters `max(VAT, high_qc.view + 1)`, the second
  by the verified high QC; the f+1 join in `timeout.rs` enters the view its signers timed out in. A restart enters only a
  view its files show it reached.
- `signed_watermark` is the maximum of the Round-1 vote, CommitVote and Timeout views: exactly what QC and TC signers signed.
- VAT with the epoch clamp: for t >= 1 it is the smaller of the next tenure window's start and the next epoch boundary. Both
  are above t and neither decreases with t, so the minimum has the same two properties. The test
  `view_after_tc_is_above_t_and_non_decreasing_for_t_from_1` sweeps it.
- Edge, view 0: VAT is not monotone at t = 0 with a small epoch, and the genesis QC has no signers. Neither matters: no TC of
  view 0 is accepted, the floor uses `max(N0, 1)`, and a key that entered by the genesis QC signed at most in view 1, below
  every collected floor.

## Alternatives

- A checksum in the vote log: ruled out for now; it changes a format the pin reads and does not help a lost file.
- Raising the operator floor to the snapshot's view on Profile 1 as well: it hides the loss and does not cover later views.
- Refusing every Profile-1 start with a lost vote log: safe, but the collected floor is enough and keeps the member.
- Withholding every undecided commit from the lock, also with a marker file: not needed, a restart then takes C from the
  marker and holds its votes; it would only stop snapshots for longer.

## Problems met

- `BlockJournal::open` changed, so the rollback test no longer ran the pin's code. It now runs a frozen copy
  (`tests/support/pin_675a9448_block_journal.rs`, checked by hash). A new test opens journals written by the new code with that
  copy, after a compaction and after an emptying: no refusal, no truncation, the same records.
- The kill test between the flag and the lock aborts a child process at the point `divergence_flag_persisted`.

## Review

An independent read found no wrong vote at a crash point in F1, F3, F5 and F8, and that the floor argument holds. Taken from it: the limit of the
collected lock (open points), the refusal text for a leftover request, and one more case: with a commit still undecided and no marker file, a Round-1
lock from the reports is no longer made durable, because the snapshot it lets through would name that commit
(`a_report_floor_waits_for_an_undecided_commit_without_a_marker_file`).

## State

Coded and committed on fix/durability-audit-20261222, not merged. Clippy with `-D warnings` is clean on n42-consensus,
n42-consensus-service and n42-node-bin (all targets, every code commit). Tests at the last code commit: 669, 709 and 126
passed, 0 failed (17 ignored by their own marks). No run of the real binary and no fleet run was made for this change.

## Open points

- A member that never voted and once started without a floor also has to collect its floor (or take a new data directory); an
  operator floor is refused there although it would be harmless. The files cannot tell the two cases apart.
- A log that is all zero beside a snapshot without votes still accepts an operator floor: a crash before the first record.
- **The collected lock is weaker than the collected floor.** A report carries one certificate, the one that enters highest. When that
  is a TC only its high QC is taken, and an f+1 join certificate gives no lock, so a reporter's own higher lock is not seen. A member that
  lost its lock can therefore come back on a lock below a committed block. The argument above bounds what the key signed; it says
  nothing about the lock. Safety then needs this member and the faulty ones together to be at most f: one other faulty member at
  n = 7, not two. Closing it needs each report to carry the reporter's lock as well, a wire change for all three clients.
- A leftover `vote_floor_request` beside a lost vote log refuses both kinds of start. It takes an older binary killed in the middle
  of a request. The way out is a new data directory; the refusal text says so.
- The argument assumes that reporters of the other clients back their answers by the same rule. Their code was not read for this.
- The floor binds votes and proposals, not Timeouts: an abstaining member may sign a second Timeout in a view it timed out in
  before the loss.
- While an undecided commit is kept out of the lock no snapshot is saved, and the node withholds its own NewView.
- No checksum in the vote log.
- F2 and F4 are on the view-0 branch.
