# devlog-316: a waiting commit that the execution head has passed

## What happened
Commits are finalized one after the other, in the order of their views. When much arrives at once after a time without messages, two roads overlap: block N is imported and its commit waits for the one before it, while the catch-up imports the blocks above N and makes them canonical. The forkchoice update to N comes after that. It names a block below the finalized one, and the execution layer refuses it ("too deep reorg"). The entry was tried again, was refused again, and all later commits waited behind it: `latest`, `safe` and `finalized` stood still while the member voted and led as before. Votes, the lock and the committed-head marker don't go through this queue.

## The rule now
A waiting entry is finished without a forkchoice update when its block is an ancestor of the execution head and that head is the committed head or an ancestor of it (`CommittedHeadResolver::committed_below`). Both are compared by hash along the parent links; while a link is missing the answer is no, and it is asked again. Another block at the same height, or a head that is not committed, never counts.

It is asked before an update is sent and again when one comes back refused. An entry finished this way does what the others do, once: the finalized mark, the packet for the phones, and its cached body is let go. No update is sent, so `safe` and `finalized` move only with the next one, and never back.

A WARN line, "a commit waits to be finalized for over a minute, and the later ones behind it", names the first entry of the queue, once a minute, whatever the cause is.

## Not chosen
Raising the finalized mark in the catch-up: the mark holds a view only. It would take the refusal of a block on another chain for "final already".

## Limits
The rule needs a committed head. A chain without the committed-head rule behaves as before.

## Tests
`committed_head_engine/passed_while_waiting.rs`: the commits behind go on, with the update sent before or after the catch-up; tags and packets; another block at that height; a head above the committed one; the WARN line.
