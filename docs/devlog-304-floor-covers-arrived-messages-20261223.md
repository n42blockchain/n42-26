# devlog-304: the floor covers every message that has arrived (2026-12-23)

## What changed

A validator without its vote record abstains and collects a vote floor from signed view reports. The abstention ends with a durable commit
above that floor. Before it ends, the member now handles every message that had arrived by then, wherever it waits: in the queues and on
the workers of the message checks, in the lane of far views, behind the signature check of `/rpc/consensus_msg/1`, in the backlogs and
channels of events, in the decoding of range replies. The floor written at the end covers what they show.

A view is shown by

- a verified certificate, also one that a message, a view report, a fetched block or a reply carries: the view it leads to. It holds nothing up. A QC leads to
  the next view, a TC to the view that the leader schedule gives after it (at a tenure above 1 the next leader's first);
- a message with a valid signature of this member's own key. A Timeout or NewView raises the floor over its view. A Vote, CommitVote or
  Proposal needs a commit above its view.

What another member claims without a certificate shows nothing.

## How

1. The engine (`protocol/arrived.rs`) only shows that the end is due. `end_abstention` makes it, when its owner says that all is handled. An engine that
   nobody told of waiting messages ends as before.
2. The orchestrator (`orchestrator/abstention.rs`) sends `NetworkCommand::MarkArrivals` with a ticket.
3. The service (`service/arrivals.rs`) closes the generation of messages. Each message holds a token of its generation until it is handed up or dropped, so
   no way out of the checks can be forgotten. When the last token is gone, a mark goes on both event channels, behind the backlogs.
4. When both marks are handled, the orchestrator ends the abstention in that step.

Messages that come after the ticket belong to the next generation and delay nothing.

While the engine abstains, a message is checked and handed up when its certificates may lead further than every one handed up before, whatever else is known
of its signer, view and block. So a copy with another certificate, or a message of a higher view with a lower one, takes nothing from it. A message of a far
view is then checked at once and does not wait in the far lane; one whose certificates lead no further is let go. The limit on far messages per peer is not
applied in the event loop.

An end that fails is tried again after 500 ms with a new ticket. A ticket without an answer is asked again every 5 s under the same number. A timer of 500 ms
looks for blocks that became durable without an event.

A message can be lost after it arrived: its check breaks off, or an event finds no room. Then the member gives the collected floor up, keeps every view shown
so far, and collects a new floor from a new round of view reports, two seconds later at the earliest. The new floor is not below the one
given up, and the end needs a commit above it. One WARN
line for each ticket tells of it. Nothing of this is written to disk, so a restart starts as any other that abstains.

In a full backlog every peer has 256 places of its own for blocks and 256 for other events that may carry a certificate; the backlogs grow by up to 2048
events for them. An event beyond the places of its peer counts as not delivered and starts no new round. A checked message that leads further than all before
is charged to no peer. A block announcement that found no room is not noted as seen.

Every view report that was checked counts for what its certificate shows, whether it belongs to the round or not and whether the round completes or not. That
holds for a QC, a TC and a JC (its f+1 signatures are verified; it leads to the lowest view among them). The highest valid CommitQC of a sync reply counts too,
also when the reply comes after its request ended.

A certificate in a block header moves neither the view nor the lock of the engine. While a member abstains it is verified and covered on these roads: a gov5
body by gossip, by push or by request (also a copy of a block that is here already), native block data with its header, and of a range reply the one that is
used as its anchor.

The network service knows from its start whether the member may abstain: not with a vote record that holds a vote or a floor.

## Alternatives

- Counting the messages in each place: every way out of a queue would have to count down.
- One mark on the consensus channel: replies with certificates come on the data channel.
- Waiting until all queues are empty: the end must not depend on empty queues.
- Another ticket after a lost message, with the old floor: the message is gone, so the new ticket would say nothing about it.
- Counters for each peer in the backlog: the count is needed only when the backlog is full, so it is taken then.

## What is kept

- Views shown by certificates and by messages of the own key are kept in memory until the end. A verified QC that leads ahead is also in the entry record.
- The highest view that a checked certificate handed up leads to decides which messages can still add something.

## Tests

`orchestrator/tests/v14_view_report/arrived.rs`: one test for each waiting place, most of them through the real network service; one peer that fills channel and
backlog; copies of a message with other certificates; a message lost unchecked, with the new round and a commit above its floor; a restart after a floor was given up; messages of the own key with a true
and a false signature; a claim of a huge view; blocks that become durable without an event; headers by each live road; no checks; no service.
Engine, network and start have their own unit tests.
