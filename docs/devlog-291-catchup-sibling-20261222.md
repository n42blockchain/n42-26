# devlog-291: a staged sibling no longer passes for the missing parent (2026-12-22)

## Problem

Liveness audit F1, confirmed on pin 675a9448 and on main d7c5e8b5. The catch-up staging map holds one block per height. With head H, two
proposals B0 and B at H+1 (neither committed) and a child D of B:

- D counted as "missing its parent" although B had been executed here: only the head and blocks from the journal replay or from catch-up counted as present.
- D's arrival started catch-up, which suspends votes (AM42).
- With B0 staged at H+1 the suffix never linked: the release needs an unbroken hash chain from the head.
- B was never fetched: the fetch guard and the stall recovery both asked "is something staged at that height", and B0 was.

Only a commit from other members that moves the head, a gap above 32 blocks (range catch-up) or a restart (the replay marks B as present) frees the
node. A view change and the fetch timers do not.

## Decision

Compare hashes where heights were compared, and count a block as present when reth validated it above the head.

- An executed, uncommitted parent is no missing parent (`executed_above_head`). Its child goes the live path; no catch-up starts.
- If the child came while the parent was still executing, the release that every loop turn tries now also starts from the highest executed block
  that a staged block builds on (`executed_h2_v4_catchup_base`). Entries at or below the base are not part of the suffix.
- The fetch guard (`h2_v4_catchup_holds`) and the search for missing parents (`unlinked_h2_v4_catchup_parents`, used by the stall recovery and by
  the hand-back from range catch-up) compare hashes. Bytes that name no block still count as staged, as before.
- A linked parent is not replaced by a sibling from a view no later than its child's (`h2_v4_catchup_keeps_parent`). An alternating pair cannot break
  the suffix or cause repeated fetches. A later view's block still replaces it.

Rejected: a staging map keyed by hash. It needs a second bound for siblings per height and touches the pruning and range code; this keeps one block
per height and the same buffer limit.

Not changed: votes stay suspended while a parent is really missing, and an executed block at or below the head is no parent (a dead fork).

New in n42-network: `gov5_header_link`, hash and parent from the header alone, so the stall recovery no longer decodes whole bodies.

## Tests

`orchestrator/tests/catchup_sibling.rs`, seven tests; at least five fail without the fix. The pin has the reproduction as an uncommitted test
(`f1_a_child_of_the_executed_lock_suspends_votes_for_good`).

## State

- [x] Fix and unit tests
- [x] Independent review (below)
- [ ] Full CI, approval
- [ ] A fleet run with the provoking steps

Known and left: if the staged block above belongs to an abandoned branch and its parent cannot be fetched from any peer, catch-up still waits for the
next block at that height.

## Review

An independent read found no safety fault and nothing that blocks the merge. Taken from it:

- Fixed: the stall recovery asked again only for parents held as native block data. A parent that was delivered and then not staged (a linked pair
  held its height), or displaced later, has a fulfilled fetch, so nothing asked for it soon. The recovery now asks for every unlinked parent once the
  head has stood still for a fetch deadline (`refetch_stalled_ancestry_gap`). Test: `an_unstaged_delivered_parent_is_fetched_again_after_a_stall`.
- Fixed: the test for a fork at the head's height now records that height, so it covers the height guard.
- Left: after a delivery the network layer refuses the same hash for about 30 s; the recovery then succeeds at a later view change.
- Left: whole bodies are still decoded in the release check while the suffix is not linked (older than this change).
- Left: `executed_above_head` checks the height, not the descent from the head. A child of an executed dead branch can end catch-up; its vote is still
  gated by execution, the justify link and the lock.
- The tests use the gov5 header layout and check the catch-up state, not an emitted vote.
