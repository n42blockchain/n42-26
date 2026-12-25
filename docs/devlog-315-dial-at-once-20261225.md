# devlog-315: two nodes that dial each other at once (2026-12-25)

A node keeps one connection per peer. When two nodes dial each other at the same instant, each has its own
connection first and refuses the other's, so both are gone. Both retried after the same 5 s on the same
beat and could meet again and again.

## Decision

After a lost connection the node with the lower peer id retries after 5 to 8 s, the other one after 12 to
15 s. Both ends know both ids, so they agree without a message. The random 3 s keep a node off the beat of
a peer that follows another rule. Due peers are looked for every second (before: every 5 s, which would
round the random part away). A due or new peer is named again after 7 s at the earliest, as a QUIC handshake
gives up after 5 s: a dial that still runs isn't counted as failed.

Not taken: allowing two connections for a moment and closing one by the ids. It reaches into every place
that counts connections, and against a peer that keeps one it gains nothing.

## Limits

- The first dials of a common start can still meet; the first retry settles it.
- The higher id waits 7 s longer. When only it can reach the other one, a lost connection is back later.
- A dial that failed keeps its own back-off with its jitter of 20 %.

## Status

Done: `crates/n42-network/src/reconnection.rs`, one timer in `service.rs`, two tests. Next: a joint start of
seven nodes in the next node run.
