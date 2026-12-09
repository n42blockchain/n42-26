# devlog-261: AM42 transport `/rpc/consensus_msg/1/ssz_snappy` (2026-12-08)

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

## Review follow-ups (2026-12-08)

The independent review of #149 approved it with follow-ups (no safety or
forgery bug). The coordinator's list, done in one commit:

1. **Delivered set filled after the engine.** Both paths now only read the
   set before the engine. It is filled only when the engine returned Ok and
   `ConsensusEngine::keeps_timeout(view, sender)` holds (current-view
   collector, a future view's collector, the future buffer, or the view is
   already behind the engine). A Timeout dropped by the view-jump throttle,
   refused, or discarded far ahead no longer holds back the other path's
   copy. This replaces the earlier "fill before, TTL covers it" choice. The
   gossip path keys the Timeout by re-encoding it to the canonical H2
   message, which the tests show matches the receiver's key.
2. **Off-loop proof bound to the exact message.**
   `AuthenticatedVoteProof::Timeout` now carries the sender, view, signature
   bytes and verifying key. The engine skips its own check only when all of
   them match the Timeout it is processing, on H2-v4 signing, and while the
   key is the sender's in that view. The contract is on
   `timeout_checked_off_loop`: the caller must have verified exactly that
   Timeout's signature over its view under that key. The test that showed a
   bad signature with the right key accepted is gone. A new test moves a
   proof onto a Timeout with a swapped signature and gets `InvalidSignature`.
3. **Tests that overclaimed.**
   - `the_v13_envelopes_on_both_paths` is now
     `..._get_their_rpc_answers_and_pass_the_topic_checks`: V13's view is
     far ahead of a fresh engine, so the engine is not run there.
     `rpc_and_gossip_agree_on_the_same_timeout_bytes` runs it.
   - `short_or_undecodable_...` is now
     `unkeyed_bytes_are_invalid_for_free_and_a_keyed_undecodable_one_costs_budget`,
     and asserts the entry counts.
   - The "reaches the engine once" tests assert the collector count
     (`ConsensusEngine::timeouts_held`).
   - The line test no longer spins when C's lane closes.
4. **Backstop.** It is sized from the swarm's `max_established_total`
   (`NetworkService::set_consensus_msg_peer_limit`, set by the node from its
   transport config; default `TransportConfig::default()`), not 512.
5. **Followers and targets.** Without keys (a follower never sets them, or
   the engine is not started), a request gets no reply, as from a peer
   without the protocol. It used to be answered 2. The sender targets
   connected validator peers only (authenticated or configured bindings).
6. **Debug forge flag.** With `N42_QUALIFICATION_FORGE_CONSENSUS=1` (debug
   builds) no rpc copy is sent, so a real-signature copy cannot overtake the
   forged gossip one.
7. **Departed mark.** Only a new connection clears it
   (`ConsensusMsgReceiver::peer_connected` on `ConnectionEstablished`). A
   request handed over after the last connection closed is admitted as
   before, but leaves the departed peer's entries first in line for eviction.
8. This devlog is 261 (#148 takes 260, #150 keeps 259).

### Spec gaps left as they are

- **Keys for the off-loop check.** The receiver checks against the
  current epoch's member keys. Profile 1 keeps the genesis set, so this is
  exact today. After a set change, a valid Timeout from the next epoch
  could be answered 1 over rpc. Safety is not affected: the engine checks
  any Timeout whose key does not match, and gossip still carries it.
- **Gossip and rpc verdicts on a corrupted signature differ.** V13's
  `timeout_corrupted_signature` passes the gossip topic's AM36 checks
  (Accept, so it is forwarded) and is answered 1 over rpc. The engine is
  the common verdict: it refuses the signature on either path.

## Delta review of df559150 (2026-12-08)

- **High 1, sender targets.** The validator-peer filter is gone. In
  unbound Profile-1 mode (no `p2p_peer_id` bindings,
  `trust_signed_messages_without_peer_bindings`, the normal mode for mixed
  gov5/rs geneses), no peer is ever known as a validator, so the filter sent
  nothing. The sender again targets every connected peer. A follower gives
  no reply, and the three-failure back-off skips it. The three-node line
  test now runs unbound, with no injected binding.
- **Medium 2, in-batch duplicates.** `handle_consensus_event_batch` no
  longer checks the delivered set in its prefilter, where no copy in the
  batch had been kept yet. Each Timeout is checked when its event is
  handled. A Gov5-topic copy, an H2V4-topic copy and an rpc copy in one
  batch now reach the engine once (test
  `copies_in_one_batch_reach_the_engine_once`, in both orders).
- **Low 1, the off-loop skip is contract-only.**
  `timeout_checked_off_loop` does not verify anything itself. The engine
  trusts the proof only because the caller (the AM42 receiver) verified
  exactly that Timeout's signature over its view under the named key. The
  binding to sender, view and signature bytes stops a proof from being
  reused for another message. It does not stop a caller that builds a
  proof without verifying.
- **Low 2.** `the_engine_skips_the_second_check_only_for_the_senders_key`
  now shows that case too: a bad signature, with a proof built from that
  same Timeout and the sender's key, is collected.

## Approval and rulings (n42-52, 2026-12-08)

#149 was approved at ad4edba7 on condition that the transport runs on
Profile 1 only. The code already gated both sides: the orchestrator's
`consensus_msg_enabled()` needs Profile 1, an H2-v4 identity and a
non-follower, and the network's `consensus_msg_serving` needs a Profile-1
H2-v4 participant. Tests now assert each gate:

- `off_profile1_and_on_followers_the_transport_is_off`: off Profile 1, and
  on a Profile-1 follower, the node sends no rpc request for its own
  Timeout, pushes no receiver settings, and does not touch the delivered
  set.
- `consensus_msg_is_served_on_profile1_participants_only`: a running
  Profile-1 participant sends its Timeout every 500 ms for 6 s to three
  connected nodes in turn: a gov5 H2 participant without
  `profile1_max_block_bytes`, a Profile-1 follower, and a swarm that lists
  the protocol under a service that is not a Profile-1 participant. Each
  has `consensus_msg_serving` off and hands nothing up, even with keys and
  base set. A Profile-1 participant control hands the Timeout up. A
  first version drove the client swarm by hand to see the failure kind
  (`UnsupportedProtocols` versus no reply), but those servers closed the
  hand-driven connection before negotiation (QUIC application close), so
  the test observes the served or not-served outcome instead.

Rulings:

- (a) A sender MAY send any of its own Timeouts over rpc, the first send
  included. This is sender-local policy.
- (b) Checking against the current epoch's key set is acceptable while the
  Profile-1 set is static (AM5). It is an open issue, next to rs F3, and must
  be fixed before any epoch change exists.
- (c) Gossip topic validation does field checks only. The engine rejects a
  bad signature, and rpc answers 1.
