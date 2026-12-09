# devlog-267: AM42 "no committee for the view": not reachable on Profile 1; V13 repinned with the two ruled cases

Date: 2026-12-09. Base: 6b912e83 (PR #156, branch `fix/am42-not-ready-busy`), on da3d0d16 (#154), on main 5638e8a8.
Transport, tests and docs. No wire change; no vote, lock or signing rule changes.

## 1. The refined ruling and the question

n42-52, 2026-12-09, refining the ruling of devlog-266:

- (i) a receiver whose loop or engine is not started answers 2 (devlog-266);
- (ii) a Timeout whose view lies in an epoch whose committee the receiver does not have is answered 2, never 1.
  Result 1 may only be given after verification against the committee that governs that view, because a sender may
  treat 1 as evidence about the message;
- (a) a receiver that is catching up with a running loop answers 0 as before. No change.

The receiver checks a Timeout against one set of keys, the current epoch's, whatever the Timeout's view
(`verify_timeout_signature`, `crates/n42-network/src/consensus_msg.rs`). Before writing receiver code for (ii) the
coordinator asked: can the validator set change on Profile 1 in n42-26 at all?

## 2. Answer: no. The set is fixed on Profile 1, so (ii) cannot arise where the protocol is served

The protocol is served only by Profile-1 participants: `consensus_msg_serving` is
`h2_v4_participant && profile1_max_block_bytes.is_some()` (`crates/n42-network/src/service.rs`, the service
constructor), the node layer runs it only when `consensus_msg_enabled()` (`profile1.is_some()`, an H2-v4 identity,
not a follower; `crates/n42-consensus-service/src/orchestrator/consensus_msg.rs:66`), and the member flag is
`profile1_node && !observer_mode && !follower_mode` (`bin/n42-node/src/main.rs`, `consensus_msg_member`).

On Profile 1 every view's committee is the genesis set:

| Where a set change could enter | What Profile 1 does | Place |
|---|---|---|
| The epoch manager's choice of set by view | Membership declared fixed: `known_validator_set_for_view` returns the current set for every epoch without a staged or recorded set | `bin/n42-node/src/main.rs:1589` (`set_fixed_membership`), `crates/n42-consensus/src/validator/epoch.rs:324-336` |
| `epoch_schedule.json` (sets staged by epoch) | The node refuses to start | `bin/n42-node/src/main.rs:1556-1566`, called at `:2797` |
| Admin add / remove validator | Refused with `H2V4ValidatorChangesUnsupported` | `crates/n42-consensus/src/protocol/state_machine.rs:1110-1137` |
| Changes carried by a proposal | The H2-v4 proposal cannot carry them; an envelope with a non-zero `changes_hash` is invalid | `state_machine.rs:1129-1131` (AM5), `crates/n42-network/src/consensus_msg.rs` (the AM36 check in `judge`) |
| Epoch boundaries | `carry_epoch_forward`: the epoch number advances, the set stays | `crates/n42-consensus/src/validator/epoch.rs:407-425`; test `a_chain_across_epoch_boundaries_passes_both_gates` in `profile1_reth_gate.rs` |

**Correction (independent review of f4526043, `/data/n42-build/audit-notes/n42-26-pr157-review-f4526043.md`, L1
and N3).** As first written, this paragraph named two unguarded paths and said neither "has anything to carry".
That was wrong in two ways:

- There were three unguarded paths, not two, and the widest was missing: a non-empty
  `current_epoch_validators` in `consensus_state.json` becomes the node's current set at start
  (`build_epoch_manager_for` in `bin/n42-node/src/main.rs`) and is then declared fixed. The second file path is
  `scheduled_epoch_transition`, staged at start with no Profile-1 check. The file is plain JSON; the statement
  "they only replay what a refused path would have produced" holds for a file the node wrote itself and not for a
  file somebody else wrote (a snapshot restored from another chain, or from before a re-genesis).
- The sync path (`validator_changes` of a synced block, `orchestrator/state_mgmt.rs`) is closed today for another
  reason than the one given: an H2-v4 node never opens an N42 sync request, so every response is dropped as
  unsolicited. Were a response accepted, a peer could attach changes to a block with a valid commit QC, because
  the H2-v4 commit and proposal signatures do not bind them.

So the claim of this section holds against peers and against configuration, and did not hold against a written
snapshot file. Devlog-269 adds the three refusals; with them the set is the genesis set at every entry by check.

Consequences for the three situations the coordinator listed:

- **A view in a future epoch, receiver an epoch behind.** The committee of that epoch is the set the receiver
  holds. The check is against the governing committee; the answer is 0 or 1, correctly.
- **The one-handler sliver after an epoch advance.** `consensus_msg_sync` re-pushes the keys on the next loop turn.
  The keys pushed are equal to the ones installed, so the sliver has no effect.
- **A view in a past epoch.** Same set, so the signature is checked against the governing committee: 1 if it does
  not verify, 0 if it does ("taken or ignored": the engine ignores a Timeout below its view).

gov5 and rs reported the same for their side (the protocol is served on Profile 1 only, with the genesis set).

## 3. What was changed

**The smallest receiver switch for "committee unknown" (needed by the V13 case, never taken in production).**
- `consensus_msg::Committees`: `Fixed(keys)` (one set for every view; the only variant the node installs, through
  the unchanged `NetworkHandle::set_consensus_msg_keys`) and `Views { first, last, keys }` (a set known for a view
  range only). `Committees::for_view(view)` returns the governing keys or `None`.
- `ConsensusMsgReceiver::no_committee()`: answers 2 and counts it; the rate-limit entry stays, as for a busy slot.
- `service.rs`, `handle_consensus_msg_event`: after the ruled admission (rate limit, decode, AM36, check slot) and
  before the signature check is spawned, the keys are taken with `for_view(timeout.view)`. `None` releases the slot
  and answers 2 (metric stage `no_committee`).
- **Note (after #159, f314143a).** The three bullets above describe f4526043. Since #159 the lookup is inside
  `ConsensusMsgReceiver::receive` (`consensus_msg.rs`): the service hands the installed `Committees` to the
  receiver unchanged, the receiver takes the keys with `for_view` after the decode and AM36 and before a
  signature-check slot is taken, and `no_committee()` is private to it. `service.rs` has no lookup and no metric
  stage `no_committee` any more; the 2 is answered with the stage `admit`, like every other answer of the
  admission. `a_views_committee_reaches_the_receiver_through_the_service` (devlog-270) runs a `Views` range
  through the service.
- Production Profile 1 always installs `Fixed`, so `for_view` is always `Some` there and the branch is not taken.
  `Views` is constructed only by tests. It is the rule stated in code for a line whose set can change, and such a
  line would also have to feed it from its epoch manager (`known_validator_set_for_view` per epoch), which nothing
  does today.

**Why not epoch tables from the orchestrator now.** I had started on a table of (epoch, keys) for the previous,
current and staged epochs. With a fixed set it would hold the same keys three times and its `None` branch would be
equally dead, at the cost of a second sync key (staged or not) and clones per epoch. Dropped on the coordinator's
instruction once section 2 was established.

**Vector.** `crates/n42-network/testdata/am42/consensus_msg.json` is now the copy at n42-rs main 655566fc5
(`crates/n42/h2-consensus/testdata/profile1/AM42/consensus_msg.json`, sha256
`0f4c9af7722c49baa0a85a9734703d69532619994f8e3700e7152885417b87a4`; before: e69a47a99, `141e249e…9723`). Messages
are unchanged; the text of result 2 is the ruled one; two cases are new:
- `receiver_not_ready`: `receiverReady: false` gives 2, then ready after the window gives 0;
- `view_in_an_epoch_without_committee`: `committeeKnown: false` gives 2.

`every_v13_case_gives_its_results` runs all nine. `receiverReady: false` goes through `serving_state` (a member
without settings is `NotReady`, answered 2 without the receiver, as the service does). `committeeKnown: false`
installs `Committees::Views` ending one view below the Timeout's and asserts 2 with no signature check.

**Review nits of #156** (`/data/n42-build/audit-notes/n42-26-pr156-review-6b912e83.md`):
- N1: the member flag is `consensus_msg_member(profile1_node, observer_mode, follower_mode)` in `main.rs`, with a
  truth-table test that also checks the source has exactly one call feeding it to `set_consensus_msg_member`.
  That is a text check of the wiring, not a start of the node.
- N3: the two "AM42: entered live operation" lines in `rejoin.rs` log `entry_view` and the view after the announce
  (which may have completed a TC).
- N5: the not-ready comment in `service.rs` says "envelope decode" and that the codec has already read the frame.
- Devlog-266: the zero-byte trace replaces "I did not trace where"; "no committee for the view" is named.

## 4. Tests

Note (same review, L2): at f4526043 the lookup lived in the service's handler and these tests ran a copy of it
written in the test file, so the handler's own branch was untested. Devlog-269 moves the lookup into
`ConsensusMsgReceiver::receive`, which the service and the tests both call.

- `n42-network`, `consensus_msg/tests.rs`:
  - `the_vendored_v13_is_rs_655566fc5` (sha pin), `every_v13_case_gives_its_results` (nine cases, both new ones
    required by name);
  - `a_view_without_a_committee_is_answered_two_never_one`: a set that ends below the view and one that starts
    above it; the valid and the corrupted-signature Timeout both get 2, no signature check, the entry kept; with
    the committee known (by range or fixed) the same bytes get 0 and 1; a fixed set has every view.
- `n42-consensus-service`, `orchestrator/tests/am42_consensus_msg.rs`:
  `on_profile1_one_set_is_the_committee_of_every_view`. A Profile-1 orchestrator with epochs of three views, fixed
  membership, eight boundaries crossed and a history of two; a set change is refused. The keys `consensus_msg_sync`
  pushes equal the engine's `known_validator_set_for_view` keys for a view in a trimmed past epoch, the current
  epoch, the next epoch and one about 10^15 epochs ahead; a Timeout for each view signed by the member gets 0 and
  one signed by another key in its name gets 1.
- `n42-node-bin`: `only_a_profile1_validator_is_a_member`.

## 5. Status and follow-ups

- Done: the question of section 1 answered (fixed set; (ii) not reachable), the vector repinned with both ruled
  cases, the switch, the nits N1, N3, N5 and the devlog-266 corrections. N2 (no test drives a count error in the
  repeat path) and N4 (the not-ready answer is not in the receiver's internal `answered` counters) are unchanged.
- Open: explicit Profile-1 refusals at three places (the snapshot's current set, its staged transition, and the
  sync path; done in devlog-269); the empty-frame mismatch
  between the snappy encoder and reader (devlog-266 section 3).
- Verification: clippy and the tests of `n42-consensus`, `n42-network`, `n42-consensus-service` and `n42-node-bin`;
  numbers in the PR. Local CI is sequenced by the coordinator.
