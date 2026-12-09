# devlog-259: AM42 transport `/rpc/consensus_msg/1/ssz_snappy` (2026-12-08)

Mixed production standard, "AM42 transport" (n42-rs 10b3f9ada), amended
2026-12-08 and ruled by n42-52; vector V13 as repinned at n42-rs e69a47a99
(`consensus_msg.json` sha256 `141e249e…9723`).

## Design decisions

- **Where each step runs.** The network service runs the receiver's ruled
  order up to and including the BLS check: rate limit by transport peer id,
  decode plus the AM36 checks the gossip topic gives the same bytes, then the
  sender's signature on the blocking pool (`spawn_blocking`), never on the
  orchestrator loop. The service answers the request (0/1/2) and hands a
  valid Timeout up as `NetworkEvent::ConsensusMsgTimeout` with the key that
  verified it. The orchestrator owns the delivered-to-engine set and hands
  the Timeout to the engine. Alternative considered: running the whole
  receiver in the orchestrator, as V14-1 view reports do. Rejected because
  the signature check would then be scheduled from the loop, and the answer
  would wait on the loop.
- **No second signature check in the engine.** A new proof variant,
  `AuthenticatedVoteProof::Timeout { signer, public_key }`, is built by
  `ConsensusEngine::timeout_checked_off_loop`. `process_timeout` and
  `collect_future_timeout` skip the sender check only when three things hold:
  the engine signs H2-v4, the proof names this sender, and the key that
  verified it is the sender's key in the Timeout's view. Otherwise they check
  as before. The embedded high QC is still verified by the engine.
- **Delivered set.** It is a `DeliveredSet` keyed by keccak256 of the
  canonical H2 message encoding, so a copy from either gossip topic and one
  from rpc agree. Entries live `base_eff / 2` (rs's option: a TTL rather than
  "fill only when the engine keeps it"), so a re-send one base later reaches
  the engine again if the engine discarded the first copy. It is separate
  from gossip's duplicate cache, which it never reads or fills. Gossip
  validation and forwarding are decided in the network service before the
  orchestrator sees the message, so an rpc delivery never suppresses
  forwarding. A gossip Timeout the set already holds is only not handed to
  the engine a second time.
- **Rate limit.** Each transport peer has its own budget of 16 live
  `(kind, view)` keys per window, read from the undecoded header. A full peer
  is answered 2, and nothing of its own is evicted. The global cap is a
  backstop sized 2 × 16 × 512 peers. Under pressure it drops expired entries,
  then departed peers' entries (oldest departure first), and never a
  connected peer's. A departed peer's entries stay until they expire, so a
  reconnect keeps its spent budget. There is no future-view bound.
- **Signature-check slots.** A `tokio::sync::Semaphore` with 32 permits.
  `try_acquire_owned` runs after decode and AM36; if no slot is free, the
  answer is 2 and the budget entry stays consumed. The permit is held until
  the check finishes.
- **Window.** It is `base_eff / 2` from the live pacemaker
  (`timeout_duration(0)`). The orchestrator pushes it to the network every
  loop turn when it changes (an atomic in `NetworkHandle`), along with the
  current epoch's member keys. Until both are set, a request is answered 2
  (not ready).
- **Sender.** Every send of this node's own Timeout also goes to every
  connected peer over the protocol: the first, each repeat every base, and
  a restart's re-send. The restart re-send is the case the gossip caches hold
  back. A peer that answers `UnsupportedProtocols` is skipped until it
  reconnects. After three sends in a row with no reply, the peer is skipped
  for 4 × base_eff. Only a result 0 marks a peer as taking the protocol
  (gauge `n42_consensus_msg_supported_peers`). Nothing received is
  republished on gossip.
- **Kinds other than Timeout** that pass AM36 are answered 0 and dropped
  (as rs).
- The protocol is listed on the swarms that list view reports (Profile-1
  validators).

## Implementation

- `crates/n42-network/src/consensus_msg.rs`: protocol id, codec (status
  framing; the reader takes chunk type 0x00 and 0x01; declared length bounded
  by `h2_v4::MAX_ENVELOPE_LEN` before decompressing), `peek_kind_and_view`,
  `ConsensusMsgReceiver` (`receive` = rate limit → decode → AM36 → slot),
  `verify_timeout_signature`, `DeliveredSet`, `ConsensusMsgSender`.
- `service.rs`: the `consensus_msg` behaviour, inbound handling, a
  blocking-pool result channel polled in the run loop, the outbound send
  (`NetworkCommand::SendConsensusMsg`), forget-on-disconnect, metrics
  `n42_consensus_msg_{requests,send_results,sent}_total`.
- `orchestrator/consensus_msg.rs`: `ConsensusMsgNode` (delivered set and
  counters), `consensus_msg_sync`, the gossip-side check in
  `handle_consensus_event_batch`, `handle_consensus_msg_timeout`, and the
  sender hook in `handle_engine_output`.
- `ConsensusNetwork` gains three defaulted methods.
- Vector V13 is vendored at `crates/n42-network/testdata/am42/`
  (byte-exact, `-text`).

## Tests

- All seven V13 cases, each from an empty receiver, with `checksInFlight`
  held as semaphore permits. Also: the vendored file's sha256, the framed
  requests decoding to the envelopes, and the codec round trip.
- The budget: junk views use up one peer's 16 keys without affecting
  another peer. Backstop eviction of departed peers only. A reconnect keeps
  its spent budget. Short and foreign-identity bytes answer 1 and cost
  budget.
- A three-node line A–B–C over libp2p: A sends its Timeout to B by rpc (B
  hands it up), then publishes it on gossip; C, connected only to B,
  receives it.
- rpc and gossip agree on the same bytes: answer 0 exactly when AM36
  accepts the bytes and the engine takes the Timeout, and 1 when the engine
  refuses the signature.
- The engine skips the second check only for the sender's key.
- Through the orchestrator: an rpc delivery then the gossip copy, and the
  reverse, each reach the engine once. Two rpc Timeouts plus the node's own
  form the TC. The live base and the keys are pushed. The node's own Timeout
  goes out over rpc.

## Status

Receiver and sender are done. A cross-client run (rs, gov5) is not done yet.

## Next

- Cross-client leg against n42-rs's and gov5's builds once both ship it.
- Decide with the coordinator whether the first Timeout of a view should go
  over rpc, or only repeats and the restart re-send (see the sender note).
