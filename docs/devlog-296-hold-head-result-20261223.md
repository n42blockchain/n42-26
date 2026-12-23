# devlog-296: the head's executed result outlasts its executed children

**Problem (open point 54).** On Profile 1 a block carries the results of its parent, so a member needs its own result for
the head to check or build any child. The registry kept the last 256 results in memory and pinned only genesis and the
bundle's block P. If more than 256 different children of one head were executed while nothing committed, the head's own
result was pushed out: no child was voted for any more. A restart loaded the last 256 records only and refused with
"no executed result for head", although the log still had it. After a compaction (1,024 records kept) it was gone for good.

**Change.** `ExecutedFieldsRegistry::hold` keeps the last `HELD` = 128 applied heads and committed blocks besides the 256,
in memory and through every compaction. The service holds a block when it is committed and when it becomes the applied head
(orchestrator and observer), and both at the start. `require_head_result` searches the whole log before it refuses, and
holds what it finds.

**Why 128 and not only the current head.** After a crash the execution layer can come back at a head some blocks below the
last one applied; its record must have survived a compaction in between. Considered and dropped: a larger window alone (it
only moves the limit), and a mark in the log format (the head is known from the consensus state at a start).

**Tests.** `the_heads_result_outlasts_its_executed_children` (a compaction and a restart), `held_blocks_are_released_oldest_first_and_stay_bounded`,
and in `profile1_deferred.rs`: 257 different children
of one head are executed through the engine, then the next child is checked, then the same after a restart from the log.

**Not covered.** Reth's tree of executed side blocks and the QMDB index have no bound by count; both keep the head.
