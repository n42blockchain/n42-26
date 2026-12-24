# 311 — a validator without a whole vote record (2026-12-24)

What a member does whose vote log is lost, short, or shows no signature of its own. The aim: its key never signs two
statements for one view. The work comes in steps, one section each.

## Step 1: what an import writes into

`n42-init-snapshot` writes only into a node directory that holds nothing a node writes. The list (`NODE_STATE_NAMES`) has
every name now: the lock, the committed head, the commits that wait, the view entry, the timeout count, the evidence of a
halt or a fork, and the block files. A name is compared up to its first dot, so a temporary file and a copy that was moved
aside count as well. A directory that cannot be read is refused; one that is not there is empty.

- The directory is looked at before the marker of the import (devlog-312) is written, and again under the directory lock.
- `process.lock`, `epoch_schedule.json` and the execution layer's own directories say nothing about a key.

Not chosen: an import that needs a wholly empty directory. The epoch schedule is an input that people put there before.

Tests: `an_unlisted_next_block_is_refused`, `cp1_init_refuses_every_file_of_a_node`. The second one takes the names from the
writers (vote log, floor request, lock, view entry, halt, block journal, header store), so a new file of theirs is asked for.

## Step 2: the lines of a stop

The log lines of a node that has halted, or that must not be restarted now, are constants in one list
(`stop_lines::STOP_LINES`). They are printed from there, and the runbook lists each of them with its meaning.

- A halt says which one it is (`HaltReason::text`): the node's own execution differs from what a committed block carries, or
  a committed block conflicts with its committed chain. The two need different steps from people.
- Evidence that cannot be read is its own reason, `HaltReason::Unreadable`. It halts, and gives no view report, as a
  conflicting commit does, since it may have been one. It is never written.
- The lines say that the evidence stays where it is and whom to ask.
- What halts a node, and what a start does with the file, is as before.

Tests: `a_halt_is_told_when_it_happens_each_minute_and_at_a_start`, `unreadable_halt_evidence_is_told_as_such`,
`a_halt_that_is_not_on_disk_is_told_as_such`, `a_fork_whose_files_cannot_be_written_is_told_as_such`,
`the_runbook_lists_every_stop_line`; the two lines of a damaged certificate in
`am50_a_failed_recheck_writes_the_marker_before_it_stops`.

## Messages of the own key, over gossip (tests only)

A member that signs nothing has to notice a message of its own key. Gossip notes the id of a message when it lets it in, so
one that is dropped after that is lost with all its copies. `message_checks` therefore refuses a peer that has used up its
places below gossip, before the id is noted. `service/own_key_tests.rs` shows this between real swarms: one peer fills its
places with false messages, then brings the true one first of all; an honest peer passes on the same bytes, and the node is
shown the view. Gossip tells the other peers to keep back a message longer than 1024 bytes before it looks at who brought
it; the second test holds that no signed message is that long (the longest is a proposal, about 750 bytes with 500 members).
