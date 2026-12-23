# devlog-296: the head's executed result outlasts its executed children

**Problem (open point 54).** On Profile 1 a block carries the results of its parent, so a member needs its own result for
the head to check or build any child. The registry kept the last 256 results in memory and pinned only genesis and the
bundle's block P. If more than 256 different children of one head were executed while nothing committed, the head's own
result was pushed out: no child was voted for any more. A restart loaded the last 256 records only and refused with
"no executed result for head", although the log still had it. After a compaction (1,024 records kept) it was gone for good.

**Change.** The log is the truth, the memory a cache of the last 256 results. A look-up that memory can't answer reads the
block's one record from the log (an index of record numbers is kept, so an unknown block costs no read). A record that
can't be read is an ERROR in the node's log and never passes as "no result" in silence.

The log then only has to keep what is still needed, and one mark decides that: the applied head. A block is executed on its
parent's state, so its result is filed after its parent's. Everything above the head (the locked block, committed blocks not
executed yet, their ancestors) therefore comes after the head's own record. A compaction drops only records from before the
oldest of the last 128 applied heads, less 1,024 more; before, it dropped all but the newest 1,024 whatever they were. While
nothing commits, the log grows by one record of 432 bytes for each executed block and loses none (10,800 views a day are
4.7 MB). Before 128 heads are known nothing is dropped. Every place that moves the head names it (`note_applied_head`: the start and
every new head, in the orchestrator and in the observer). A call that is missed costs disk space, not a result.

**The order is enforced in one place.** Both ways a block is executed (the import's state-root job and the leader's build)
file through `ExecutedFieldsRegistry::insert_child`, which refuses a result whose parent's isn't there. A block filed twice
keeps its first place, also one whose record was damaged and is written anew. Genesis and a CP1 pivot have no parent here;
they are pinned, and a pivot can be filed again after its descendants, so while a pinned block is one of the last heads
nothing is dropped.

**After a restart** the list of heads is empty, and nothing is dropped until 128 are known again. A head need not be
committed: a locked block is imported again to build on it, and a restart can begin there while the others go on with another
child of the committed block (found by the review of this version). To lose the committed head's result now takes 128 locked
blocks imported one after another without a commit. The first entry is the head the node starts at, named before the block
journal's replay: the execution layer's persisted head, or its persisted ancestor if the consensus snapshot is on another
branch. A compaction after the replay therefore keeps the record of the block the next crash can come back to.

**Why 128 heads.** After a crash the execution layer can come back at a head some blocks below the last one applied.

**Mends on the way.** A failed rewrite of the log no longer counts as a failure to file (a leader dropped the block it had
sealed), and after a rename whose directory could not be synced nothing more is filed until it is; the first filing after a start syncs it
once, as the last process can have ended in between. A record is written at the place that follows from the count of whole records, so half a record
left by a full disk is written over and no later one becomes unreadable. A result only the log has is compared when the block
is executed again: the same one isn't filed twice, a different one is refused, as for a result in memory.

**What this replaces.** The first versions (d48bf054 to f939c09f) held results in memory: the applied heads, the committed
blocks, the locked block, and an eviction order renewed by each use as a parent. Six reviews each found a case in which a
result still needed left memory while the log had it, the last one after a restart: the lock had moved from A to its child B,
more than 256 other children of A had been filed, the start held B only, and the execution layer had A and didn't execute it
again. The coordinator asked whether the holds were needed at all once the look-up reads the log. They are not; they are gone.

**Tests.** In `executed_fields.rs`: `a_stall_costs_no_result_from_the_head_on` (8,192 siblings on the head and as many on its
child, a compaction, a restart), `the_log_drops_what_is_older_than_the_last_heads`, `a_log_without_a_known_head_only_grows`,
`a_crash_after_a_replay_finds_the_persisted_head_again`, `a_result_is_refused_before_its_parents`,
`a_restart_on_an_uncommitted_head_keeps_the_committed_ones_result`, `a_compaction_keeps_the_first_of_two_records`,
`a_failed_compaction_costs_no_result`, `nothing_is_filed_until_the_files_name_is_synced`,
`nothing_is_dropped_while_a_pinned_block_is_a_head`, `a_result_in_the_log_only_is_not_filed_twice`, `a_damaged_record_is_written_anew_at_its_place`,
`a_record_after_a_failed_one_is_readable`. In the service: `the_start_and_every_applied_head_are_noted`,
`every_new_head_of_the_observer_is_noted`. Through the engine, in `profile1_deferred.rs`: 257 children of one head, then the
next child is checked before and after a restart; then 257 children of a block that is only locked, a restart, and the
locked child is checked and imported.

**Not covered.** The Profile-1 header gate keeps 4,096 headers, oldest out first: after about nine hours of stall with an
executed sibling in every view it refuses further children of the head until a restart (mended in devlog-297). The engine test's restart resets the
results only; it plays no journal replay. Reth's tree of executed side blocks and the QMDB index have no bound by count; both keep the head. As before,
a damaged record in the middle of the log makes the next start cut the log there.
