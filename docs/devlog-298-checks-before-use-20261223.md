# devlog-298: consensus messages are checked before they are used, kept or passed on

**Purpose.** Every consensus message is checked in full before the node uses it, keeps it or passes it on, and the node's own events come first.

**Design.**
- *Order of the checks:* known content, sender's signature, the message's own certificates; then it is noted as seen, handed to the
  engine, and accepted for forwarding. Nothing is remembered of a message that failed. `n42-network::message_checks` holds the
  queues, one per delivering peer and served in turn; `service/checks.rs` the wiring; `message_verifier.rs` in
  n42-consensus-service the signature checks, which run on their own threads. Gossip, the direct stream and
  `/rpc/consensus_msg/1` take the same road.
- *Budgets:* failed checks are charged to the delivering peer, never to the member a message names. A stranger beyond its budget is
  cut; a member is paused, and its own votes then arrive through the others. While others wait, one in four messages served comes from the peers beyond their budget, in turn.
- *Queues:* 256 messages per member, 64 per stranger, 256 for all strangers together.
- *Far views:* eight places per signer, four of them for one deliverer; one check a second per signer.
- *HighTC:* no signature covers it and nothing uses it. It is decoded as absent, certificate or malformed bytes, and never decides a message's
  fate. A message with a malformed one is used without the HighTC and goes no further. Copies are told apart by what is signed plus the certificate that counts.
- *Copies that go on by a topic:* a first copy in any case; then three of a Timeout or NewView, each with a higher certificate, and four of a proposal, each
  with another justify (one with the same justify and a higher PrepareQC while a place stays free for another justify). Below the lock only a first copy goes on,
  and it takes none of these places. For a proposal that is the lock this node had when the first copy came. What went on is noted apart from what the engine got.
- *Copies for the engine:* every higher one. A second copy of a member's Timeout counts once; its higher certificate raises the lock and is the one a TC carries.
- *Repeats:* gossipsub publishes the same bytes once. A Timeout that is said again goes on by request to the connected peers, at most
  once in 30 s for each (signer, view), with the highest certificate known here; the engine gets such a repeat at most every 4 s. An own message that no peer was there to hear
  is offered again, the same bytes, until its view ends.
- *Old views:* messages of views more than 256 back are ignored without a check, unless their certificate is above the lock.
- *Rate limit of the request protocol:* one entry per (kind, view, signer) and peer. A signer outside the committee is answered 1 without an entry; where
  the committee isn't known all signers share one.
- *Own events first:* they have their own lane above the network's, and a turn of the network's lane ends after 20 ms.
- A Profile-1 validator needs a peer allowlist (`N42_PEER_ALLOWLIST_MEMBERS`) and doesn't start without one; `N42_PEER_ALLOWLIST_OFF=1` is for test networks.

The select loop and the order of the checks hold for the native routes too.

**Alternatives.** Checking on the orchestrator's loop: it would hold up the node's own work. Changing gossipsub so that it repeats bytes: a vendored
copy to maintain; the request protocol does it without one. Cutting members beyond a budget: one that only relays would be silenced.

**Measured.** Own events behind 1,000 messages in a release build: median 12.5 ms, 99th percentile 13.7 ms (bound 50 ms).
Seven members of this version on one host, 1 s blocks, three strangers sending 2,000 messages with false signatures a second each: every one ended at the
member it was sent to; block interval 1.00 s and time to a quorum 34 ms, as without. With three peers on one member, at 70 and at 3,200 such messages
a second from each, 60 s twice: the longest wait of any message there was 96 ms and 175 ms, and 58 blocks a minute came, as without.

**Tests.** `message_checks.rs` (rules, budgets, queues), `tests/message_checks_real.rs` (real swarms and the real verifier), `tests/own_events_first.rs`, and tests of
the engine for second copies and certificates.

## Failed checks by member (2026-12-23)

`n42_message_checks_charged_total{peer, reason}` counts every failed check under the configured member that delivered the message; `reason` is `bad_sender`,
`bad_certificate` or `changes_hash` (an envelope with a changes hash, refused before the check and not in `n42_message_checks_total`). Peers that aren't on the
allowlist share the label `unlisted`, so the number of labels is bounded by the list. The first one of a listed member, and then at most one a minute, is a WARN
line with the peer. The member named delivered the message; it need not have made it.
