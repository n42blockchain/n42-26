# devlog-297: a header the gate has let go is read from the store

**Problem (open point under 54).** The Profile-1 header gate admits a block only on a parent it holds, and it held the last
4,096 admitted headers, oldest out first. After as many executed siblings of one head (about nine hours of a stall with a block
in every view, or less when leaders seal more than one) the head's own header was gone: every further child was refused with
`ParentUnknown` until a restart. A gate that had let genesis go could admit no first block.

**Change.** The same principle as devlog-296: the memory is a cache, and no block is held for its role.

- A parent, a block to vote on, or a link of the walk to a QC's block that isn't in memory is looked up by its hash: in the
  header registry if this node filed an executed result for it, else in `native_headers.store`, which holds only blocks this
  node made canonical. The registry alone is no proof, as it remembers headers that were merely received. What is read back must
  hash to the hash asked for; a parent goes back into the memory (`n42_profile1_headers_read_back_total`).
- A block that was executed and only locked is in neither once the registry (8,192) has let it go. The block journal has it, and
  the orchestrator takes the parent's header from there before it refuses a child.
- Genesis is in no store, so it stays in memory.

A header that can't be found is refused as before, and the refusal isn't remembered, so the block is taken later if the header
turns up. A look-up costs one read of about 1 KiB; the walk to the QC's block reads at most 256, and usually none.

**Alternatives.** Holding the head's, the lock's and the committed blocks' headers in memory: rejected for the results in 296,
each hold left a case out. A larger capacity only moves the time.

**Many blocks sealed in one view.** Traced on this occasion: a leader that seals many different valid blocks for one view does
get them all executed. The engine asks for the first proposal only and reports the second as equivocation, and a gov5 body is
taken only for a hash a verified message names. But a block pushed on the native block data channel is imported as soon as its
header passes the gate: the seal, the leader and the view are checked, not whether the view already has a block. With this change
and 296 that costs no header and no result a member needs, only the execution time and the memory of reth's side blocks.

**Tests.** `a_parent_let_go_by_memory_is_read_back_by_its_hash` (parent, both vote checks, a wrong header, genesis),
`the_ancestry_walk_goes_on_through_stored_headers`, and in `journal_replay_admits_a_child_of_a_persisted_block_above_the_seeded_head`
the journal's copy with and without a journal. Each of the seven changed places was taken out once; a test failed each time.

**Status.** Done. Open: a bound on the different blocks of one view that are executed from the native channel (decision needed).
