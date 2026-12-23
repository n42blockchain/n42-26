# devlog-296: the head's executed result outlasts its executed children

**Problem (open point 54).** On Profile 1 a block carries the results of its parent, so a member needs its own result for
the head to check or build any child. The registry kept the last 256 results in memory and pinned only genesis and the
bundle's block P. If more than 256 different children of one head were executed while nothing committed, the head's own
result was pushed out: no child was voted for any more. A restart loaded the last 256 records only and refused with
"no executed result for head", although the log still had it. After a compaction (1,024 records kept) it was gone for good.

**Change.** `ExecutedFieldsRegistry` holds the last `HELD` = 128 applied heads (`hold_head`) and, apart from them, the last
128 committed blocks (`hold_commit`) besides the 256, in memory and through every compaction. The service holds a block when it is committed and when it becomes the applied head
(orchestrator and observer), and both at the start. `require_head_result` searches the whole log before it refuses, and
holds what it finds.

**Why 128 and not only the current head.** After a crash the execution layer can come back at a head some blocks below the
last one applied; its record must have survived a compaction in between. Considered and dropped: a larger window alone (it
only moves the limit), and a mark in the log format (the head is known from the consensus state at a start).

**Found by the review of the first version (d48bf054).** Heads and commits shared one queue: 128 commits without execution
(blocks commit by their certificate alone) pushed the applied head out, and only a restart brought it back. They now have a
queue each. A block released from its hold went to the front of the eviction order, so memory kept the oldest results and
dropped the newer ones; results now carry their filing number and return to their own place. A compaction took held results
from memory only and lost one that had left it before it committed; it now takes them from the log.

**Found by the second review.** The locked block is neither committed nor the applied head, and while no view gets a quorum
every proposal is another child of it: 256 of them pushed its result out in the same way. A result read as a parent's
(`parent_executed_fields`: to build or to check a child) now becomes the newest in the eviction order, so a block whose
children keep coming outlasts them. This needs no knowledge of the lock. A failed append left half a record, which made
every later record unreadable: the next append first cuts the file back to the last whole one. A compaction writes a held
or pinned result the file has lost again from memory.

**Found by the third review.** The use as a parent is known in memory only. After a restart the locked block's result could
be missing while the log had it: the start now holds it beside the head and the committed block, before the journal's
replay, and the loop does the same once for each lock learned later (a node that stopped before it held the certificate of a
block it had executed). A compaction keeps every result that is in memory, whatever its place in the file.

**Found by the fourth review.** The locks went into the queue of the applied heads: with a quorum back and local execution
standing still, 128 locks pushed the head's result out, the fault the commits had before. The lock now has a place of its
own, given up when it moves. And a lock can move before the block is executed here; each such look-up read and checked the
whole log (up to 4,096 records) under the registry's mutex. The registry now knows which blocks the log has.

**Found by the fifth review.** A block had no fresh place in the eviction order while it was held. When the lock moved from A to
a child B that this node had not checked yet, with more than 256 other children filed in between, A's result left memory at
that moment: B could not be checked, and this node gave no vote on it. A parent's use now counts while the block is held, and
the block a lock moves from becomes the newest. Of two records of one block a compaction keeps the later, as a look-up does.
The lock tests look at the result the registry returned, not only at the call. Left as it is: a log that cannot be read when
the lock moves is reported (ERROR) and not tried again until the next lock or a restart.

**Tests.** `the_block_a_lock_moved_from_is_still_there_for_the_new_one`, `the_heads_result_outlasts_its_executed_children` (a compaction and a restart),
`commits_without_execution_do_not_push_the_head_out`, `released_blocks_leave_in_the_order_they_were_filed`,
`a_compaction_keeps_a_held_record_that_left_memory`, `an_applied_head_holds_its_result`,
`a_parent_in_use_outlasts_its_children`, `a_compaction_restores_kept_records_the_file_has_lost`,
`an_append_after_a_failed_one_is_readable`,
`a_parent_in_use_is_in_the_log_after_a_compaction`, `a_start_holds_the_results_the_next_block_needs`, `a_lock_that_moved_holds_its_result`,
`locks_without_execution_do_not_push_the_head_out`, `a_lock_holds_its_result_until_it_moves`, and in `profile1_deferred.rs`: 257 different children
of one head are executed through the engine, then the next child is checked, then the same after a restart from the log, then 257 children
of a block that is only locked.

`every_new_head_of_the_observer_holds_its_result` fails when any of the observer's three holds is taken out.

**Not covered.** Reth's tree of executed side blocks and the QMDB index have no bound by count; both keep the head.
