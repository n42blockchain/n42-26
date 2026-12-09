# devlog-269: Profile 1 fixed-set guards (snapshot at start, sync path); AM42 committee lookup in the receiver

Date: 2026-12-09. Base: f4526043 (PR #157, branch `fix/am42-unknown-committee`), on 6b912e83 (#156), da3d0d16
(#154), main 5638e8a8. Source: the independent review of f4526043
(`/data/n42-build/audit-notes/n42-26-pr157-review-f4526043.md`), findings L1, L2, N3 and check 7.
No wire change; no vote, lock or signing rule changes. One start-up refusal is new (section 1).

## 1. A Profile-1 node refuses a consensus snapshot that names another set (L1)

**Problem.** "On Profile 1 the set is the genesis set for every view" (AM5) was enforced against peers and
configuration, and only argued for the node's own `consensus_state.json`:
- a non-empty `current_epoch_validators` becomes the current set at start (`build_epoch_manager_for`,
  `bin/n42-node/src/main.rs`), is used for the start-up set, the node's own index and the peer bindings, and is then
  declared fixed, so it would be the verify set of every view;
- `scheduled_epoch_transition` is staged at start, and the engine activates a staged set at the next epoch boundary.

The file is plain JSON. A snapshot restored from another chain, or from before a re-genesis with other keys, would
make the node check honest members' messages against keys that do not govern the view (for AM42: answer 1 without
a check against the governing committee), while the header gate keeps the genesis set.

**What a healthy Profile-1 node writes** (read from the writers, and pinned by a test that runs the engine):
- Writers of the file: four (corrected after the review of f314143a, which found the fourth).
  `ConsensusService::build_snapshot` (`orchestrator/state_mgmt.rs`, every save) is the only one on a Profile-1
  path and stores the genesis set. The Gov5 bootstrap bundle (`bootstrap.rs`, after `same_validators` against
  the configured set and an equal fault tolerance) and the Gov5 state converter
  (`bin/n42-node/src/bootstrap_main.rs`) store the set and f of the consensus-config file they were given, not
  of the genesis. `scripts/chain94-fleet.py` reads the converter's file, requires an empty
  `scheduled_epoch_transition`, 7 validators and f = 2 in the config's address order, sets `p2p_peer_id` on each
  entry and writes one copy per node; it changes only a field the check does not compare. The last three belong
  to the gov5 lane (`N42_CONSENSUS_CONFIG`, `N42_GOV5_*`), which Profile 1 refuses, so no Profile-1 node reads
  their output.
- `scheduled_epoch_transition`: always `null`. `build_snapshot` stores `EpochManager::staged_epoch_info()`, and
  nothing stages a set on Profile 1; both bootstrap writers store `None`.
- `current_epoch_validators`: with epochs on (`epochLength > 0`, as on chain 94), the tuple
  `(current epoch, ValidatorSet::validator_infos(), fault tolerance)`: one entry per validator in index order,
  each with `address`, `bls_public_key` (48 bytes; written as a JSON array of 48 numbers, and read from that
  form or from hex) and, when bound, `p2p_peer_id`. With epochs off the field is `null`; that cannot occur on
  Profile 1, whose genesis requires `epochLength >= 1`.
  The set it is taken from is the one built from the genesis at the first start, or from the previous snapshot,
  so it is the genesis set by induction.
- Format at the cutover pin: `git diff 104df49c HEAD` shows no change to the snapshot struct and its serde in
  `persistence.rs` (the file itself gains the new check function), and is empty for
  `validator/set.rs` (`validator_infos`) and `n42-chainspec/src/lib.rs` (`ValidatorInfo`); the snapshot writer in
  `state_mgmt.rs` stores the same three fields. `n42-primitives/src/bls` has additions and one changed re-export line, no change to the key encoding. A snapshot written by
  104df49c therefore reads the same and no second format needs handling.

**The check** (`n42_consensus_service::persistence::profile1_snapshot_names_genesis_set`, called from
`refuse_profile1_foreign_snapshot_set` in `main.rs` right after the snapshot is loaded, before anything is restored
from it; the genesis set is `initial_validator_set`, which on Profile 1 comes from the genesis alone):
- `scheduled_epoch_transition` present: refused, whatever it stages.
- `current_epoch_validators` absent, or with an empty list (the reader ignores an empty list): accepted.
- Otherwise it must equal the genesis set: the same number of validators; at every index the same BLS public key
  (48 bytes) and the same address; the same fault tolerance. Compared by position, because the index is the
  validator's identity in every signature bitmap.
- Not compared: the epoch number stored with the set (older snapshots kept it at 0 across boundaries, and the
  reader migrates it), and `p2p_peer_id` (a transport binding, not part of the committee; the node keeps using the
  snapshot's bindings as before).
- Not Profile 1, or no snapshot: nothing is checked. Other lines restore a dynamic set as before.

The refusal names the file and the first difference and tells the operator to restore the node's own
`consensus_state.json`. It is a start-up error in the shape of `refuse_profile1_epoch_schedule`.

**Risk considered: refusing a live validator's own snapshot.** The check runs on every restart. It can only refuse
when the stored list differs from `initial_validator_set` in length, key, address or fault tolerance. The one
writer on a Profile-1 path stores exactly that set (above; the gov5-lane writers store their config file's set),
and the stored form round-trips through the same `validator_infos()` the
check reads the genesis with. A genesis whose set changed under an existing data directory is the case the check
exists for. I did not run it against a real chain-94 data directory (the keys are frozen and the files are not
mine to read); the evidence is the writer code, the format diff against 104df49c and the tests of section 4.

**Alternative not taken.** Ignoring the snapshot's set on Profile 1 and always using the genesis set would also
close the hole, without a refusal. It would silently run a node on a snapshot that belongs to another chain (its
view, lock and vote watermarks would still be restored). A stop with a clear reason is safer.

## 2. Validator changes on the sync path are refused on Profile 1 (N3)

`ConsensusEngine::apply_validator_changes_from_sync` (new, `state_machine.rs`) replaces the direct call to the
epoch manager in `handle_sync_response` (`orchestrator/state_mgmt.rs`). On Profile 1 a non-empty list returns
`H2V4ValidatorChangesUnsupported` through the same `refuse_set_change_on_profile1` the admin path uses; nothing is
staged or left pending, and the service logs the error as it already did for a failed apply. An empty list is a
no-op on Profile 1. Other lines are unchanged.

Why it is wanted although the path is closed today: what closes it is that an H2-v4 node never opens an N42 sync
request, so a response is dropped as unsolicited. That is a property of another code path. The H2-v4 commit and
proposal signatures do not bind `validator_changes`, so if a response were ever accepted, a peer could attach any
list to a block with a valid commit QC.

The block itself is imported before this point; the refusal drops the attached changes, not the block.

## 3. The committee lookup is in the receiver (L2)

At f4526043 the lookup by view sat in the service's handler, and the tests ran a copy of those lines; two
mutations of the handler passed every test. Now:
- `ConsensusMsgReceiver::receive` takes `&Committees`. After the admission (rate limit, decode, AM36) it looks up
  the keys for the Timeout's view; without them it answers 2 (`no_committee`, now private) **before** a check slot
  is taken, so there is no slot to release. With them it takes the slot and returns
  `Received::Verify(envelope, keys, permit)`.
- The service passes its installed `Committees` and uses the keys it gets back. It has no branch of its own.
- The tests' helper calls the same `receive`. The metric stage of this answer is `admit` (the receiver's
  `answered[2]` counts it); the separate `no_committee` stage of f4526043 is gone.

The review's mutations, re-run against this layout (section 4): ignoring the view range, and holding a slot on the
2 path, each fail a test.

## 4. Tests

- `n42-consensus-service`, `orchestrator/tests/p1_fixed_set.rs` (new):
  - `a_healthy_profile1_snapshot_names_the_genesis_set`: a Profile-1 orchestrator ends views with real Timeouts.
    With epochs off the stored set is `null`. With epochs of three views, a snapshot is built at each of ten
    views (three boundaries crossed), saved to a file and loaded: `scheduled_epoch_transition` is `null`, the
    stored set equals the genesis set index by index, and the check accepts each. A set rebuilt from the last
    snapshot, as at a restart, is accepted again.
  - `a_snapshot_naming_another_set_is_refused`: another key at one index; the same keys in another order; another
    address; one validator more; one less; another fault tolerance; a staged transition (even to the genesis set).
    Accepted: another stored epoch number, a peer binding, an empty list.
- `n42-node-bin`: `a_profile1_node_refuses_a_snapshot_of_another_set`: the start-up wrapper on snapshots read from
  a file. Profile 1: no snapshot, the genesis set and no stored set pass; another key and a staged transition are
  refused with the reason. Not Profile 1: both foreign snapshots are restored as before.
- `n42-consensus`: `profile1_refuses_validator_changes_from_sync` (Profile 1: refused, nothing staged or pending;
  empty list fine; off Profile 1: staged as before).
- `n42-network`: `a_view_without_a_committee_is_answered_two_never_one` now also asserts that no check slot is held
  after a 2; it and the V13 test run `receive` itself.

Not tested: `handle_sync_response` end to end with changes attached (the engine method it calls is tested); the
`main` call site of the snapshot check other than by the wrapper's test.

## 5. Status and follow-ups

- Done: L1 (two snapshot refusals), N3 (sync refusal), L2 (shared `receive`), the devlog-266 and -267 corrections.
- Unchanged from the review: N1 (the member-flag test is a text match), N2 (`Committees::Views` and
  `set_consensus_msg_committees` are public and used by tests only), N4 (the vector says nothing about the retry).
- Open: the engine still activates a staged set at an epoch boundary without a Profile-1 check
  (`advance_epochs_through_view`); with the entries closed nothing can stage one, so this was left alone.
- Verification: clippy and the tests of `n42-consensus`, `n42-network`, `n42-consensus-service`, `n42-node-bin`;
  numbers in the PR. Local CI is sequenced by the coordinator.
