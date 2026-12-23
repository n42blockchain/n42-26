# devlog-297: a header the gate has let go is read from the store

**Problem (open point under 54).** The Profile-1 header gate admits a block only on a parent it holds, and it held the last
4,096 admitted headers, oldest out first. After as many executed siblings of one head (about nine hours of a stall with a block
in every view, or less when leaders seal more than one) the head's own header was gone: every further child was refused with
`ParentUnknown` until a restart. A gate that had let genesis go could admit no first block.

**Change.** The same principle as devlog-296: the memory is a cache, and no block is held for its role. A header that isn't in
memory is looked up by its hash, and what is read back must hash to the hash asked for:

1. in `native_headers.store`: the blocks this node made canonical, and the certified ones a snapshot import wrote;
2. in the header registry, if this node filed an executed result for the block. The registry alone is no proof, as it remembers
   headers that were merely received;
3. in the block journal, for a block that was executed and not committed: a lock and its uncommitted ancestors. The orchestrator
   asks it for a missing parent and for a missing link of the walk to the QC's block, one after another, at most 257 times.

Genesis is in no store, so it stays in memory. A header that can't be found is refused as before, and the refusal isn't
remembered. A read is about 1 KiB; the journal's is a whole block, after which the header is in memory again.

**The store misses less.** It was filled from the registry only, so a block that committed after a long stall, or after a flood
of gossiped headers (they are remembered before their seal is checked), could be missing for good. The writer now makes the header
from reth's, with the zero registry root and the hash check that serving uses. A write that fails is only logged, and a sweep covers
the last 8,192 blocks. An observer has no journal, only the store and its own results.

**A node's own blocks** are executed before any gate sees them, so their result doesn't prove that they were admitted. An own block
is therefore not read back by its result; it goes through the gate's rules, as before, now with the journal behind them. A block the gate refused for good is
never read back.

**Alternatives.** Holding the head's, the lock's and the committed blocks' headers in memory: rejected for the results in 296,
each hold left a case out. A larger capacity only moves the time.

**Review.** The first version didn't ask the journal in the walk (two uncommitted blocks out of memory would have stopped every
child of the lock), let a refused own block be voted for by the detour of its result, and trusted the store to be complete.

**Many blocks sealed in one view.** Traced on this occasion: a leader that seals many different valid blocks for one of its views
does get them all executed. The engine asks for the first proposal only and reports the second as equivocation, and a gov5 body is
taken only for a hash a verified message names. But a block pushed on the native block data channel is imported as soon as its
header passes the gate, which checks the seal, the leader and the view, not whether the view already has a block, and the leader
may use any of its views above the parent's. Each costs an execution, a synced result record, a synced copy in the journal and a
side block in reth. A bound for all clients is being written (ruling 58).

**Tests.** `a_parent_let_go_by_memory_is_read_back_by_its_hash` (parent, both vote checks, a wrong header, genesis), `a_header_of_the_installed_store_is_held`, `an_own_block_the_gate_refuses_is_not_read_back` (also: a received header
without a result is no parent), `the_ancestry_walk_goes_on_through_stored_headers`,
`the_walk_to_the_qcs_block_finds_uncommitted_blocks_in_the_journal`,
`journal_replay_admits_a_child_of_a_persisted_block_above_the_seeded_head` (the parent from the journal, and without one),
`a_forgotten_header_is_made_from_reths`. Each source and each place that asks was taken out once, 12 in all; a test failed each time.

**Not covered.** The walk runs before the seal is checked, so an unsealed header with a real old QC can cost up to 256 small reads
when the chain below the head is out of memory. The checks of a vote for another member's block don't ask the journal: it would take 4,096 admissions between a
block's import and its vote.
