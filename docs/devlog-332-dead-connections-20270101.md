# devlog-332: dead connections are closed (2027-01-01)

One connection per peer is allowed. After a network cut the old connection of a peer that dials again is dead, but it counts until the kernel gives
it up, and the new one is refused. In a trial over two machines with a cut of 60 s, two peers were back only after 51 and 58 s.

## Decision

- A connected peer of which nothing arrived for 5 s is asked for its status, every 5 s. Nothing for 20 s: its connection is closed.
- A dial refused for a limit, from a peer of which nothing arrived for 10 s on the connection it has: that one is closed, and the next dial gets in.
  The peer id is proven by the handshake before the limit is looked at, so only the peer itself can bring this about.
- After such a close the same peer's next connection is not closed for silence within 20 s.
- Anything that arrives counts: gossip, subscriptions, requests, answers, identify. A peer that doesn't know the status request, or resets its stream,
  has answered as well. Data on its way does not count until it is complete, but the
  status answer comes on its own stream beside it; a link that is held up for less than 15 s by a large block stays.
- The close runs through `ConnectionClosed`, where the states of the peer are cleared as before.
- A refusal over a limit is logged, at most one line a minute for each peer. The two lines of a good status exchange are `debug` now, as they come
  often on a quiet chain.

Not chosen:

- Several connections per peer. Gossipsub 0.50.1 sends our topics on a peer's first connection only, also when that one closes later, so a peer that
  starts anew on the second would not learn them; its send queue is shared by all connections, the dead one included; and direct requests are spread
  over the connections by request id.
- libp2p's ping. Not every client answers it, and one that resets the stream instead of refusing the protocol looks like a dead one.

## Tests

- `a_dead_connection_gives_way_when_its_peer_dials_again`: a second dial beside a live connection is refused and closes nothing; nothing gets through
  for 15 s and the connection stays; then the link is dead, the peer dials again and gets in, and votes pass both ways by gossip and direct.
- `a_dead_connection_is_closed_without_a_dial`: closed after 20 s; a silent peer that doesn't know the status request stays connected.

## Open

Closing a dead connection waits for its last bytes to reach the socket; if the socket's buffer is full, it ends with the kernel's timeout as before.
