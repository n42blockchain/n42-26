# devlog-271: AM42 receiver, sender index before the signature-check slot (2026-12-09)

## 1. Ruling

n42-52 (2026-12-09, direct) pinned the order of a READY `/rpc/consensus_msg/1` receiver, the same on
n42-rs, gov5 and n42-26:

1. rate limit by transport peer id (refused: 2);
2. decode and the stateless AM36 checks (fail: 1, whatever the view);
3. the committee that governs the Timeout's view (absent: 2, whatever the sender index);
4. the sender's index against that committee (out of range: 1);
5. a signature-check slot (none free: 2);
6. BLS check of the sender's signature (fail: 1).

Another kind than a Timeout is unchanged: rate limit, decode, stateless checks, then 0.
A receiver that is not ready answers 2 at the earliest point it can; that position is not pinned.

## 2. What n42-26 did before

`ConsensusMsgReceiver::receive` took the slot right after the committee lookup; the index was looked up only
inside `verify_timeout_signature`, on the blocking thread. So a Timeout naming an index the committee does
not have was answered 1 when a slot was free and 2 when all `MAX_VERIFY_IN_FLIGHT` (32) were taken. Steps 4
and 5 were in the opposite order.

## 3. Change

`crates/n42-network/src/consensus_msg.rs` only:

- `sender_in_committee(envelope, keys)`: the Timeout's sender index is below the committee's size.
- `receive`: after `Committees::for_view`, a sender outside the committee is answered through
  `not_a_member()` (result 1, counted as the other 1 answers). No slot is asked for, no signature is
  checked, the rate-limit entry recorded at step 1 stays.
- The module's and `receive`'s doc comments state the six steps.

`verify_timeout_signature` keeps its own `keys.get(sender)`: it is a public function with other callers'
contract (returns `None` for an index it cannot find), and it costs nothing. Engine, gossip and the
service handler are untouched; the service calls `receive` as before.

Design choice: the check sits in `receive`, next to the committee lookup, rather than in `judge` (which has
no committee) or in the service (which would split the ruled order over two files; #159 moved the lookup
into the receiver for that reason).

## 4. Reach on Profile 1

The node installs `Committees::Fixed` with the validator set's keys by index
(`orchestrator/consensus_msg.rs` -> `set_consensus_msg_keys`); on chain 94 that is 7 keys. A member signs
with its own index in that set, so an honest sender never names an index the committee does not have: the
new answer is reachable only by a peer that sends an index >= the set size (>= 7 on chain 94). Such a
request was already answered 1 whenever a slot was free; the only observable change is that it is 1, not 2,
while all 32 slots are in use, and that it no longer holds a slot or a blocking thread.

## 5. Tests

- `consensus_msg::tests::a_sender_outside_the_committee_is_answered_one_before_a_slot`: the V13 Timeout
  (sender index 1) against a one-member committee: 1 with 0 slots free and with 32 free, no signature check,
  permits unchanged, counters `[0, 1, 0]`, the rate-limit entry kept; 1 as well on a closed semaphore (the
  slot is not asked for). A member with no slot: 2; with a slot: 0. Committee unknown: 2 whatever the index,
  slot or not.
- `consensus_msg::tests::sender_in_committee_bounds`.
- `service::view_report_tests::a_views_committee_reaches_the_receiver_through_the_service`: a fourth row
  over libp2p: every slot of the server taken, a committee without the sender: answer 1, nothing handed up.
- `consensus_msg::tests::another_kind_is_not_judged_by_its_signer_index` (ruling on other kinds: only the
  committee-independent checks apply before the drop with 0; a signer index is not judged for a kind the
  transport does not carry): a well-formed Vote naming voter 0xFFFFFFFF is answered 0 with 0 or 32 slots
  free and against a one-member committee alike, with no signature check and no slot; the same Vote cut
  short is answered 1. Both passed without a production change (`h2_fields_in_range` bounds views only).
- Vendored V13 stays 0f4c9af7...87a4 (rs 655566fc5); rs is correcting the newer vector and adds the step
  "bad index, no slot free -> 1". All nine vendored cases pass unchanged.

Local probe, not committed: rs's V13 candidate (branch fix/am42-sender-index-after-committee d375b9842,
sha256 c4084059...4724, 15 cases, 26 steps, not final) run through `every_v13_case_gives_its_results` in
place of the vendored file: every step passes with this change, including
`sender_index_is_a_committee_check` (index 0xFFFFFFFF: committee unknown 2; known 1; known with 32 checks
in flight 1).

Mutation (throwaway worktree, not committed): with the new check removed from `receive`, both the receiver
test and the service row fail (see the PR text for the output).

## 6. Status and next

- Done: the order above on n42-26; clippy and the tests of n42-network and n42-consensus-service.
- Next: vendor rs's corrected V13 when its sha256 is published (tests-class).
- Open, with n42-52: a validly signed Timeout(v) whose HighQC.View >= v (gossip / engine / TC verification
  on the three clients); no code change until ruled.
