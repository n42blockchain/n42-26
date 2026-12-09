# devlog-266: AM42 "not ready" answers 2; the own Timeout counted on the announce path

Date: 2026-12-09. Base: da3d0d16 (PR #154, branch `fix/p1-timeout-followups`), itself on main 5638e8a8.
Liveness, transport and tests only; no vote, lock, floor or signing rule changes, no wire change.

Two parts:
1. the coordinator's ruling on the AM42 result byte (item 7 of `/data/n42-build/audit-notes/n42-26-next-pin-issues.md`,
   left open in devlog-263 section 4);
2. the findings of the independent review of #154 at da3d0d16
   (`/data/n42-build/audit-notes/n42-26-pr154-review-da3d0d16.md`: L1, N3, N5 in code, L2, N1, N2 in devlog-263).

The branch is stacked on #154 because part 2 changes the code and the devlog #154 adds.

## 1. A member that is not ready answers 2 on `/rpc/consensus_msg/1/ssz_snappy`

**Ruling (n42-52, 2026-12-09).** Result 2 means "not accepted now; the sender backs off and may retry". It covers
the rate limit, no free signature-check slot, and a receiver that is not ready. The not-ready answer is given
before decode and BLS and consumes none of the peer's rate budget beyond the request itself. The sender behaves as
it already does for 2. No wire change.

**Before.** The network service answers requests only when the node layer has handed it the rate-limit window and
the members' keys (`ConsensusMsgShared`). `ConsensusService::consensus_msg_sync` sets both on the first turn of
the consensus loop. Until then the service dropped the response channel: the sender saw a failed send, and after
three of them set the peer aside for four base timeouts (48 s at a 12 s base). A validator that had just started
therefore missed its peers' Timeouts over rpc for up to 48 s after it became ready. The same silence is also the
intended answer of a follower, whose node layer never sets the keys, so the two cases could not be told apart
inside the service.

**Change.**
- `crates/n42-network/src/consensus_msg.rs`: `Serving { Unsupported, NotReady, Ready }` and
  `serving_state(serving, member, settings)`. `RESULT_RATE_LIMITED` keeps its name and value; its doc now gives
  the ruled meaning.
- `crates/n42-network/src/service.rs`: `NetworkService::set_consensus_msg_member(bool)` (default false). In
  `handle_consensus_msg_event` the state is computed first. `NotReady` answers 2 at once through
  `answer_consensus_msg` (metric `n42_consensus_msg_requests_total{result="rate_limited",stage="not_ready"}`):
  the request bytes are not looked at, `ConsensusMsgReceiver` is not called, so there is no rate-limit entry, no
  decode and no signature check. `Unsupported` stays silent (the metric's stage label is now `not_served`; it
  was `not_ready`).
- `bin/n42-node/src/main.rs`: the flag is set to `profile1_node && !observer_mode && !follower_mode`, the same
  roles for which `consensus_msg_enabled()` is true in the node layer.

**What "ready" means here.** Narrowly: the consensus loop of a validator has run its first turn and set the
window and the keys of the current epoch. Not ready is the time between the network service starting and that
turn: engine not started, start-up import and replay, no validator set handed over yet. A node that is running
its loop and catching up is ready: its engine takes Timeouts (they are how it learns the view to jump to), so
refusing them there would slow recovery. This is the reading of "still importing/syncing" used here; if the
coordinator wants 2 during catch-up as well, that is a node-layer switch on top of this one.

**Sender.** Unchanged. `ConsensusMsgSender::on_sent(.., Some(2), ..)` already clears the unanswered-send count
and leaves the peer a target without marking it as supporting the protocol; the next Timeout (one base timeout
later at the latest) is the retry. The retry-after of 48 s is reached only by silence.

**Cost to the receiver.** One byte per request, no state. The request was already read by the codec (bounded by
`MAX_ENVELOPE_LEN`), as for a rate-limited request.

**Alternatives.**
- Answer 2 from every serving node without settings: a follower would then answer too and look like a member
  that never gets ready. Rejected; the follower keeps the silence the AM42 review asked for.
- Have the node layer push a "ready" flag: one more shared value with the same information as "the settings are
  there". The role flag is fixed at start and needs no synchronisation.

**Vector.** rs is to add a V13 case "receiver not ready -> 2". It was not published when this was written; the
tests use the ruled value. The case should be added to `every_v13_case_gives_its_results` when it is.

## 2. The own Timeout is counted wherever it is signed again (review L1, N3, N5)

- **L1.** `announce_timeout` (`crates/n42-consensus/src/protocol/rejoin.rs`), in a view already timed out, signed
  and sent the Timeout but did not count it, so the gap #154 closed for the timer repeat remained until the next
  repeat (at most one base timeout). The check moved into one helper,
  `ConsensusEngine::count_own_timeout(view, msg)` in `timeout.rs`: if the current view's collector does not hold
  this node's index, the message goes to `process_timeout`. The repeat path and the announce both call it.
- **N5.** When the count fails in the repeat path, the old quorum check now still runs and the count's error is
  returned after it. The check also requires the collector to be the current view's (it always is; the condition
  makes the fall-through independent of that).
- **N3.** `timeout_resent_with_no_collector_is_counted`: with `timeout_collector == None` in a timed-out view,
  the repeat and the announce each create the collector and count the own Timeout once. It runs on a Profile 1
  and on a non-Profile-1 engine (L2: the count is not Profile-1 only).
- The comment in the repeat path names both failures of the first signing (N1).

No test drives an error from `process_timeout` in the repeat path (N5): the review found none reachable before
the add, and I did not build a fault hook for it.

## 3. Tests

- `n42-network`, `service.rs`: `a_member_not_ready_answers_two_before_any_decode`. Two real swarms over QUIC; the
  client is a bare swarm so it can send arbitrary bytes. A member without settings answers 2 to 20 different
  garbage requests (more than the 16 keys of a ready receiver's per-peer budget), to 8 unkeyed bytes and to the
  valid V13 Timeout; nothing is handed up. After the settings arrive the same bytes get the ruled answers: 1 for
  the unkeyed bytes, 0 for the Timeout (a spent `(kind, view)` entry would give 2), the Timeout is handed up, and
  a repeat inside the window gets the rate limit's 2. A non-member without settings gives no reply.
- `n42-network`, `consensus_msg/tests.rs`: `the_serving_state_table`; `the_sender_keeps_a_peer_that_answers_not_ready`
  (30 answers of 2 after two unanswered sends: still a target, not marked as supporting, the unanswered count
  restarts, the first 0 marks it).
- `n42-consensus`, `state_machine.rs`: `timeout_first_signed_by_an_announce_counts_toward_the_tc` (both orders, as
  the repeat test of #154) and `timeout_resent_with_no_collector_is_counted`.

A zero-byte request got no reply from the not-ready member in a first version of the test; the test uses 8 bytes
instead. The trace, from the independent review of 6b912e83
(`/data/n42-build/audit-notes/n42-26-pr156-review-6b912e83.md`, check 5): `frame_encode` of an empty payload emits
nothing (`snappy_pool.rs`), so the wire is the single length byte `00`. The reader requires a snappy stream
identifier even for a declared length of 0 (`gov5_rpc.rs`, `read_framed_payload_within`), reaches the end of the
stream and returns `UnexpectedEof`. libp2p reports an inbound failure, the handler never runs and the stream closes
without a byte. So the node's own encoder writes an empty frame its own reader refuses. The failure is the same on
ready and not-ready nodes and on followers, creates no state and reveals nothing; an empty request sent with a
stream identifier does reach the handler (2 when not ready, 1 when ready). Not changed.

## 4. Status and follow-ups

- Done: item 7 as ruled; review findings L1, L2, N1, N2, N3, N5. N4 (a comment in a #154 test) is not touched.
- Open when this was written: the rs vector case; whether catch-up should also answer 2 (section 1); and a case
  this devlog did not name, "no committee for the view" (the review's L1, scenario B): the receiver checks a
  Timeout against the one set it holds, whatever the Timeout's view. All three are closed in devlog-267: the vector
  is vendored, catch-up with a running loop stays 0 by ruling, and the missing committee cannot arise on Profile 1 from peers or
  configuration (a written snapshot file could still name another set until the refusals of devlog-269).
- Verification: clippy and the tests of `n42-consensus`, `n42-network` and `n42-consensus-service`; the numbers
  are in the PR. Local CI is sequenced by the coordinator.
