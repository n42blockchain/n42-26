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

Test: `cp1_init_refuses_every_file_of_a_node`. It takes the names from the writers (vote log, floor request, lock, view
entry, halt, block journal, header store), so a new file of theirs is asked for.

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

## Step 3: a lock without its vote record

A durable lock beside a lost vote log shows that the key took part, not what it signed. The start was refused as "partial";
a member can do better, since its lock is whole.

| Vote log beside the lock | Profile-1 member of a set with others | Any other node |
|---|---|---|
| absent, 0 bytes, all zero, or marked by a start that found no log | keeps the lock, signs nothing, waits | refused as partial |
| the same, and a floor from the operator (0 too) | refused, nothing is written | refused as partial |
| cut off, damaged, an unknown marker; or a damaged lock | refused | refused |

- `persistence::classify_journal_at_start` decides this before the first write. `classify_journal` is as strict as before.
- The wait is the one of any lost record: `vote_record_loss` first, then the mark in the vote log. The highest view known here
  counts the lock's view, so the floor is above it, and the restored lock stays in force.
- A floor is refused because nothing here can check it against what the key signed.
- `refuse_signing_with_a_lock_alone` stands behind it: if the plan of such a start is anything but to wait, the start ends.
- The WARN line names the view and the block of the lock.

Tests, all in `v14_view_report/lock_alone.rs`; the order of the checks in the node's start is held by
`a_start_with_a_lost_file_keeps_the_lock_and_the_view_bound`.

## Step 4: what the vote log holds during a wait

While a member waits, `vote_log.bin` has a long form of 104 bytes (`wait_record.rs`), written as a whole by a temporary file,
a sync, a rename and a sync of the directory.

| Bytes | Field |
|---|---|
| 0..24 | the last vote, commit vote and Timeout, kept |
| 24..32 | 2^64 - 1, "no floor in force" |
| 32..40 | the marker `N42WAIT1` |
| 40..44 | version 1; the reason (1 lost, 2 no own signature, 3 an own message heard); bits: 1 a message was lost unchecked, 2 the marker of a new key lay here |
| 44..52 | the GIVEN floor, 0 for none |
| 52..60 | the LEAST value of any later floor |
| 60..68 | the highest own message that asks for a commit above it |
| 68..72 | how often the key was heard elsewhere |
| 72..104 | blake3 of the bytes before |

- **A floor collected from reports is only a least value on the disk.** After a restart it is collected anew, not below the
  old one, and no commit ends the wait by it: the messages that had come before the stop are gone, and one of them may have
  shown a higher view of this key. A given floor has a field of its own; nothing writes it yet.
- The floor is on the disk before the engine takes it. If that write fails, the round is asked again.
- An own message that came back is on the disk too. Alone it ends nothing: it shows a view that the key signed in, not that it
  signed nowhere above. With a floor, the commit lies above both, after a restart as before it.
- While the log has this form it takes no vote, commit vote or Timeout. That stands behind the engine, which signs nothing.
- `signer_state.bin` is written before the end: the floor, the view and block of the lock that ended the wait. The end itself
  is one rename to the ordinary log. A stop before it leaves a wait.
- A log of another length, or with a marker, version, reason, bit or checksum that is not known refuses the start. A version
  that does not know the form refuses it by its length.
- The least value also covers what an earlier wait ended with, and the views in the log itself.

Not chosen: a second file beside the short log. Two files can disagree after a stop, and a version that knows only the log
would go on by it.

Tests: `v14_view_report/wait_log.rs`. Two of them start a child process: one is stopped at each write of the beginning, the
collected floor and the end; the other is killed while it waits.

## Step 5: floor 0

- Floor 0 ("no key of this chain ever signed") is one write: the marker of a new key, in place of a floor record and then the
  marker. A stop before it leaves a log that says nothing, so a lost record; after it the key is new.
- The first signature ends the marker. Blocks beside it were therefore followed, and the start goes on. It votes nowhere up
  to the highest view that it reached or stores, also when its floor was raised since. Before, such a member had to wait.
- What cannot be read whole (a header without a view, a damaged entry record) may name any view: the member waits.

The marker of the start itself stays a write before it: what is stored can be checked only later in a start, and a refused
floor 0 must leave no marker.

Tests: `v14_view_report/new_key.rs`, one with a child process that is stopped at each write; `stored_view.rs` for the start.

## Step 6: a floor that nothing explains

A log with a floor and without any signature of the key, a Timeout included, is explained by the marker of a new key, or by
`signer_state.bin` with the same floor and a lock not below the one it names. Without either it counts as lost for a member
that can wait: its floor becomes the least value. A log with any signature, below or above the floor, is an ordinary record,
and the floor binds. A node that cannot wait starts as before.

Tests: `v14_view_report/unexplained_floor.rs`.

## Step 7: a retired directory

A file `handed_over` says that the key of this directory signs from another one. Every start refuses it, whatever the file
holds: before the command runs, and again under the directory lock, before the role of the node is read. An import refuses it
as well. Nothing writes the file yet.

Tests: `a_retired_directory_is_refused`, `an_unfinished_import_is_refused_first`, `cp1_init_refuses_every_file_of_a_node`.

## Step 6b: a floor from the operator, and the flag for one from reports

A floor above 0 waits like a collected one. `given_floor.rs` decides about it before anything is written, and that the member waits is the first write of the start (`vote_log.bin`, long form, field GIVEN). It is taken in three cases:

1. The directory is new: no file that a node writes. What an import leaves is allowed, and the head must still be the one of the import. The floor is then held once against the views that are stored.
2. The log says that the member waits with a given floor: the same or a higher one.
3. The log holds a floor collected from reports: at or above the least floor.

A lost record takes none: nothing here can check a floor against what the key signed. The refusal carries the way out, and `FLOOR_HELP` says how a floor is worked out. The only validator of a set signs at once in a directory without any trace of a view; everything else about a lost record is refused there.

`--consensus.floor-from-reports` is for the command line only and is kept nowhere. Two places look at it: the one that asks for reports and the one that takes their floor.

What counts against a given floor: an own message of any kind above it (the end then needs a commit above that message), and a lost message beside such an own one (then only a floor collected since ends the wait, also after a restart). A lost message of anybody else counts nothing: the floor lies above all that this key may have signed.

In the network, while the engine waits: messages that name the own key come first in the queue of their peer, and the peer before the others; they take its places. Their signature is checked apart from the certificates, and twice if the check breaks off. If it breaks off again, the given floor ends nothing in this process. An own view that finds no room stays in one place, is offered in every turn, and holds back the answer that would end the wait. What a full peer sends is refused unread, so a copy from another peer still comes in; one line a minute names the peer and the count.

This helps, it proves nothing: an own message that nobody sends again is not heard, and more than f members in this state stop the chain.

Shared vectors: `lost-records` 7, `late-floor` 6, `start-commands` 1 to 3. Not run: the cases of a handover (no such command here), of the flag for a first start, and of own messages heard by a member with a complete record.

## Step 8: the first start of a whole chain with a floor

With a floor above 0 every member waits for a commit above it. When all members start from one import, nobody makes that commit. `--consensus.first-start-head NUMBER:HASH` says that this is such a start. It is for the command line only and is kept nowhere.

`first_start_floor` (`cp1_anchor.rs`) checks the import before anything is written: its head is the named one, the block after it is here with its body, the CommitQC names that block, and the floor is at least two above the highest certificate. `given_floor_of_a_start` takes the flag in a directory that holds nothing but the import; a used one, a lost record, no floor or floor 0 are refused.

The start has two writes. The first one is that of any given floor: the member waits. After the floor was held against what is stored, `begin_first_start` replaces the log in one write by the floor and the marker of a new key. The member signs from then on, Timeouts at once, votes and proposals above the floor. A stop in between leaves a member that waits; the flag may be given once more as long as the floor was not yet held against the stored views. A member that signs, or waits for another reason, leaves the flag out with a warning.

The flag is a statement of the operator about ALL members; nothing here can check it. The text for a chain that starts over and the runbook section say who decides and what must hold.

Shared vectors run now: the flag cases of `start-commands` 1 and 2.
## Step 9: a member that hears its own key

A message with a true signature of the own key is evidence only above everything that the member can have signed itself. The base (`own_key_base`) is the highest of: the views signed in, the vote floor, the views entered and being entered, and where the last wait ended (the floor or the commit, whichever is higher; `signer_state.bin`). The kinds are proposal, vote, commit vote, Timeout and NewView: each is on the disk before it leaves, a NewView through its entry. A view report is signed without a record and shows nothing; neither does a header.

At a member that signs, the first message above the base sends it back to waiting. The wait is one write of `vote_log.bin`: the reason, the view as the given floor and as the own view, and the count. The member is silent in memory before that write, so a failed one changes nothing for this process; it is tried again every half second, and no commit ends the wait before it holds. An operator's floor does nothing in such a wait. Any lost message bars it, as the lost one may have been of the own key.

During any wait an own message of any kind now asks for a commit above it. Before, a Timeout beside a collected floor only raised the floor of the end; but it may stand beside a vote that did not come back. Above a given floor the first one is counted, above a collected one none is. The count outlives the wait.

The network looks for the own key at every member (`EngineMarks::own`), above the base only: what the member sent itself and gets back takes its usual way.

An equal message shows nothing, and one that never comes in is not noticed. The wait does not make a second process safe.

Shared vectors: `own-messages` 1 and 2, and the cases of a complete record in `start-commands-3`. A view that was only entered counts in the base, one of the two readings that `own-messages-2` allows. What a second case and two blocks for one view lead to comes with step 10.
## Step 10: the halts and their ends

Four halts, each with its own text:

1. A fork: two committed blocks in conflict. Both sides are certified, the one of the start through the verified last CommitQC and the parent hashes.
2. A second signer: a member that signs hears its key above its base, and the count was not 0. The view and the count are in the vote log before the halt.
3. An own double signature: another block than the one that this process signed for in that view, by the same kind. At any time, also in a wait and below every base. The engine keeps the last 4096 blocks in memory (`OwnBlocks`), noted at each of the five signatures for a block; the network reads the same list and shows such a message even if its view is long past. The evidence has the signed bytes and the signature. After a restart the blocks are not known, and nothing follows.
4. The own execution differs from a committed block. Before, only a difference in the carried fields halted, and any other refusal was an error line. Now every refusal of a committed block does, before the commit or after it, whichever road it came by: the cache of refused blocks hands each new one to the loop.

What is left without `profile1_halt.json`: after a second signer the member waits for a commit above the message, and the next one after its return halts again. The other three stand for good in their directory. A second file, `profile1_halt_final.json`, is written first; with either of the two the node starts halted and writes the other. So nothing has to check a refused block again before signing: this directory never does. A second signer whose view could not be written is final too, and so is evidence that cannot be read.

A halted node drops what comes in. It need not listen for its key: a final halt has no return, and after a second signer the member waits above the message that halted it.

Shared vectors: `own_messages_and_the_count`, each case also with a restart after every step, and the two for another block in `own-messages-2`.

## Step 12: the own key in a certificate, and what counts as signed

A certificate of either round, or a timeout certificate, that verifies and has this member's key among its signers shows a signature of that key, as an own message of its view does. Above all that the directory knows it signed it has the same effect: during a wait only a commit above it ends the wait, and a member that signs goes back to waiting. The floor was too low, or a second process holds the key; the WARN line says so. One without the own key shows nothing, and one that does not verify shows nothing.

The base of step 9 changes with it, for messages and certificates alike. It is the highest of the views signed in (votes, commit votes, Timeouts, the own proposal in work), the floor in force and the end of the last wait. A view that was only entered shows no signature, so it does not count any more: in an older copy of a directory that was put back, a signature between the two is evidence. A certificate would hide itself too, as it makes the member enter. Two exceptions. A NewView leaves no record but the entry into its view, so it is evidence only above the views entered; the network keeps the two bases apart, and its event says which kind a view is of. And after a floor from view reports, which may lie below an old signature, the views entered count as before; `signer_state.bin` says where the last floor came from. The own place among the signers is looked up in the validator set of the certificate's view.

Such a message may lie below the last commit that is here. So a member that signed until then waits for a commit above all of: the message, its base, the view entered, and the highest commit it knows, placed or not. That view is the floor and the own view in the record of the wait, and holds over a restart. A member with a lost record waits as before.

This stops an older copy only if such a message or certificate comes before it signs. It is a help, not a proof.

Each certificate of a consensus message is looked at before the message is used, dropped or kept for later. The others are those of a header, a reply with blocks, a view certificate, a view report (a join certificate too, by the Timeouts in it) and a commit that is offered. The bit is read first, so a check of the signatures is paid only where the key is named above the base: never while this member alone holds its key and its record is whole. A certificate that is never checked, such as one in the middle of a range reply, shows nothing.

The operator's text on the flag of a first start is wider and stricter: it may also be used where some members go on in their old directories, if no quorum forms without every member that goes on and each of those holds the highest committed block; once for each key, and to nobody from the first commit above the floor on that all running members hold. The program cannot check that.


## Step 13: after a second reading

- A message of anybody else that is lost unchecked bars nothing under a floor of the operator, also after an own message above that floor: the wait then ends above the own message. A lost one that names the own key bars the floor there, as before. After an own message at a member that signed there is no floor of the operator, and any loss counts.
- A given floor below the least one of the record is refused also where a lower one was given before.
- A member whose given floor is barred for good, and that may collect none, is told of a new data directory and no more of another floor.
- Floor 0 after an own message of view 1, a Timeout too, does not end the wait. That came with step 9, which notes each kind; now a test holds it.
- The flag of a first start on a record of the member's own is left out with a warning, and the start goes on by the record. A test now holds that for a member that signed, one that waits after an own message, and one whose wait is over.
- `--consensus.first-start-head` names the block AFTER the import's head, number and hash, as the CommitQC of the import names it. The head itself is refused. The least floor is as it was.


## Step 14: refusals that judge no block, and what comes first

- The header gate refuses twice without a look at the block: its header is not known under that hash yet, or the node has no gate. The engine reports INVALID for both, and the list of bad blocks took them; a commit for such a block would halt the node for good. Their text starts with `BLOCK_NOT_JUDGED`, and the list leaves them out.
- A fetched commit certificate, and that of an import, is looked at for the own key before it moves the view. After a floor from view reports the views entered count as signed, so such a certificate hid itself.
- An own double signature at a member that signs is one write of the vote log first, the wait after an own message. A stop before the evidence is written leaves a member that waits, not one that signs.
- If one file of the evidence of a halt is damaged, the other one says which halt it was.
- `--consensus.first-start-head` names the block of the CommitQC on which the member is locked at the start; with a bundle that is the block after its head. The refusal names the number and hash that are wanted. An import whose CommitQC names its head itself is refused.
- After a restart another block of the own key, for a view signed in before, is not noticed: the vote log holds views, no blocks. The runbook says so.

## State

Steps 1 to 14 are done.
