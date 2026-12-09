# devlog-270: Profile 1 follow-ups, tests and documentation only

Date: 2026-12-09. Base: main e404ff9a (with #154, #155, #156, #157, #158 and #136), then merged with main
563a454f (#159) for section 7. Branch `test/p1-followups-20261209`.

The coordinator pre-approved "tests-class" follow-ups of the reviews of #155, #158, #159 and #136. This change
touches no production line: test modules, `tests/` files, test data, documentation and doc comments only
(section 5 gives the proof). Items that would have needed a production change are left out and listed in
section 4. The items first left out because #159 was not on the base were done after the merge (section 7).

## 1. AM46 vector, cleaned copy (n42-rs 8e6616f2e)

n42-rs removed AM46's own deadlines from the shared vector once all three clients had merged AM46a. The new
`vectors.json` is fd01b8b1…1958 (it replaces a5c49ed5…d8ad of 2b1301613); `SHA256SUMS` and `PROVENANCE.md` are
updated, the copy is byte-exact (`git show 8e6616f2e:<path>`).

Removed upstream, and what the tests do now:

| Removed or changed | Tests |
| --- | --- |
| `deadlineMs` on the 17 `anchorRows` | The AM46 column check is gone. Where a deadline was bounded by AM46's, the bound is computed: `am46aDeadlineMs <= anchorMs + timeoutMs` |
| Top-level `restart` (4 rows) | `am46_restart_rows` (integration) and `am46_vector_restart_rows` (engine) are removed; section 2 replaces the second |
| `am46DeadlineMs` in `am46a.rows` and `am46a.restart` | Replaced by the computed bound `anchorMs + timeout` |
| `anchoredWouldBeMs` of the six `unanchoredArms` is AM46a's anchored deadline | Compared with `profile1_view_timer_deadline_ms` at the same instant and `c`, in the integration test and in the engine test (a check of the vector's value against this build's formula); the engine's arm must differ from it and from the engine's own anchored deadline (below) |

One detail in the engine test `am46_vector_unanchored_arms`: the f+1 row runs on seven members (with four, the
member's own Timeout completes a TC), so its engine has back-off group 3, while the vector's value is on its
constants (n = 4, g = 2). The comparison with `anchoredWouldBeMs` therefore uses a pacemaker built on the
vector's constants, not the engine's. For that row the vector's value (825500) is not one the seven-member
engine could arm (its own anchored deadline is 816000), so "differs from `anchoredWouldBeMs`" says nothing about
the engine there. After the review of 262b2c8d (L3) every row also asserts that the arm differs from the anchored
deadline computed with the engine's own pacemaker. Both inequalities are implied by what the rows already
assert exactly (`deadline == deadlineMs`, anchor delay 0, margin 0); they state the intent.

Files: `crates/n42-consensus/testdata/profile1/rs/AM46/`, `crates/n42-consensus/tests/profile1_am46.rs`, the
test module of `crates/n42-consensus/src/protocol/state_machine.rs`.

## 2. #158 review L1: the 15 restart rows through the real restart path

`am46a_vector_restart_rows_through_recovery` (engine test module). For each of the 15 `am46a.restart` rows:

- a donor engine commits one block, which gives a lock on a real block (non-genesis highQC), the committed QC
  and the view after it;
- the engine under test is built with `ConsensusEngine::with_recovered_state` from those, Profile 1 rules are
  set, the anchor is installed with a header lookup that answers P for the highQC's block only and records every
  hash asked, and `restore_timeout_count` makes the restart arm at `restartMs`;
- seven cases per row: the count from the snapshot (c = 0, 1, 4, 9) and from the timeout-count journal
  (c = 1, 4, 9, with the snapshot holding 0). 105 cases.

Checked in each: the journal is used exactly when it is offered, the view and `c` are kept, the header of the
highQC's block is the one read (for `I > 0`), and the armed deadline, margin `m(0)`, anchor and `base_eff` are
the row's. The expected values come from the vector, not from the production function, which was the weakness of
the removed test (its engine also held the genesis highQC, so the header lookup was never called).

`am46a_vector_restart_rows` (the arm called directly, four counts) stays.

## 3. #155 fourth review T1: a null-hash filter polled after two commits

`a_null_block_hash_filter_polls_every_block_committed_since_the_last_poll` (`committed_rpc/tests.rs`). A filter
installed with `"blockHash": null` is polled at N = 10, then blocks 11 and 12 commit and the next poll must
answer both; then three more. The existing test commits one block between polls, where "from the cursor" and
"the head" are the same block, so the poll-path check (`names_a_block_hash` in the `FilterKind::Logs` arm) had
no test that fails when it is reverted.

## 4. Documentation (#136 third review, P1 to P3), and what is left out

`crates/n42-mobile-ffi`:

- P1, `README.md` and `include/n42_mobile.h`: a `*.corrupt-*` file must not be deleted before a floor is set.
  Removing it without a record turns the state back into "record missing", where the first verified block sets
  the floor; doing so is an explicit decision, not a clean-up.
- P2, same two files: read `salvaged_min_floor` (`n42_signed_record_info`) before `n42_set_signed_floor`. It is
  read from the damaged file without a checksum; an implausible value still makes the call return 0, the floor
  cannot be set again and the key signs nothing more. The remedy is a new key, or removing the corrupt copy as
  the deliberate act of P1.
- P3, `src/signed_record.rs`: the module doc and the doc of `open` said a corrupt record yields
  `Floor::Pending` and that the first block sets its floor. They now describe `Floor::Required`. Doc comments
  only.

Left out:

- **#159 review N3, N4 and the devlog corrections of its check 7** were left out at 262b2c8d, because #159 was
  not on that base (e404ff9a). Main then moved to 563a454f with #159; they are done in section 7.
- **The hub switch's `main()` wiring** (devlog-264 open item, #155 review L2). The decision is taken inline in
  the node's start-up closure in `bin/n42-node/src/main.rs`; the two functions it calls (`starhub_port`,
  `starhub_disabled`) have their tests. Covering the wiring needs either the branch extracted into a function
  (a production change) or a test that starts a node. Not done here.

## 5. Checks

- `cargo test -p n42-consensus -p n42-node -p n42-mobile-ffi`: no failure. `cargo clippy --all-targets -- -D
  warnings`: clean. rustfmt on the touched files adds no diff over the base.
- Mutations, in a second throwaway worktree, never committed:

| Mutation of a production line | Test that fails |
| --- | --- |
| `restore_timeout_count` arms `arm_view_timer` (`timeout(c)` from now) instead of the restart arm | `am46a_vector_restart_rows_through_recovery` |
| `view_timer_slot_anchor` asks the header of the zero hash, not of the highQC's block | same |
| `arm_restart_timer` passes `SlotAnchor::NONE` | same |
| `reset_for_restart_anchored` sizes the arm with a non-zero count | same |
| The poll's `FilterKind::Logs` arm tests the `blockHash` key's presence instead of `names_a_block_hash` | `a_null_block_hash_filter_polls_every_block_committed_since_the_last_poll` alone (the other 23 `committed_rpc` tests pass) |
| `profile1_view_timer_deadline_ms` returns AM46's `anchor + timeout` | `am46_unanchored_arm_rows` (`anchoredWouldBeMs`), `am46_vector_unanchored_arms` |

- Tests-only proof (at 262b2c8d): `git diff e404ff9a --stat` lists test data, two `tests` files, documentation,
  and two source files with a test module or doc comments. `state_machine.rs`: every hunk is below the
  `#[cfg(test)] mod tests` line. `signed_record.rs`: every changed line is a `//!` or `///` line.
  `n42_mobile.h`: comment lines only. Section 7 repeats it for the whole branch against 563a454f.
- Two effects of the allowed comment edits on the compiled `n42-mobile-ffi` library, found by the review
  (neither is a logic change): the doc lines added above the code in `signed_record.rs` shift the line numbers
  that the `tracing` macros embed in their callsite metadata; and `ios.rs` has
  `const N42_C_HEADER: &str = include_str!("../include/n42_mobile.h")` (crate-private, read only by tests), so
  the header's comment text is the value of a compiled constant and changes with it.
- On the mutation table: the first row is not specific to the new test. With `restore_timeout_count` arming
  `arm_view_timer`, two tests already on main fail as well (`am46_view1_on_a_fresh_genesis_is_anchored`,
  `am46_vector_anchor_rows_through_view_entry`). A narrower mutation (the restart arm only when c = 0, else
  `timeout(c)`) is caught by the new test and by `restart_arms_the_base_timer_whatever_the_persisted_count`
  (review run). In these mutations the new test fails first on "the highQC block's header is read", before the
  deadline comparison.

## 6. Follow-ups

- The `main()` wiring of the hub switch, if the branch is extracted into a function.

## 7. After the review of 262b2c8d and the merge of main 563a454f (#159)

Review: `/data/n42-build/audit-notes/n42-26-pr160-review-262b2c8d.md` (tests-only: yes). `origin/main` was merged
into the branch (plain merge; the only conflict was the `DEVLOG.md` index, both lines kept in number order).
Still no production line.

**Review text fixes.**
- L4, `n42_mobile.h` and README: the remedy for an implausible `salvaged_min_floor` comes before
  `n42_set_signed_floor`, not after it (after the call the record exists with that floor). Also stated: removing
  the copies takes effect at the next open, and every `*.corrupt-*` copy counts.
- L5: the poll test's comment said "block 13"; block 16 is meant.
- L3: the extra `assert_ne!` in `am46_vector_unanchored_arms` (section 1).
- L1, L2 and the two compiled side effects: sections 4 and 5 above.

**#159 review N3**, `a_views_committee_reaches_the_receiver_through_the_service` (`n42-network`, `service.rs`
test module). Three member servers over libp2p, each with `Committees::Views` installed through
`set_consensus_msg_committees`, and the V13 Timeout sent by a bare client swarm: a range above the Timeout's
view and a range below it answer 2 and hand nothing up; the range holding the view answers 0 and hands the
Timeout up with the sender's key. A service that turned the range into a fixed set before calling `receive`
would take the Timeout in the first two. No test hook was needed.

**#159 review N4**, `the_genesis_set_main_builds_passes_the_snapshot_check` (`bin/n42-node/src/main.rs`, test
module `profile1_snapshot_set_tests`). The set is built as `main` builds it, from the V1 genesis
(`Profile1Config::from_raw_genesis`, `consensus_config()`, `ValidatorSet::try_new` on `initial_validators` and
`fault_tolerance`). The snapshot's set is read from the genesis JSON in the test (addresses, `blsKey`, f = 1),
saved and loaded, so the order, keys and f that `main` derives are compared with an independent reading. The
chain's own snapshot passes; the same members in another order, f = 0, and another key at index 1 are refused.
It does not commit a block (the review's second half of N4; the commit path stays covered by
`p1_fixed_set.rs`).

**Devlog corrections (#159 review, check 7).** devlog-269: four writers, with `scripts/chain94-fleet.py`; the
two bootstrap writers and the script store a config file's set and are gov5-lane only; `bls_public_key` is
written as a JSON array of 48 numbers (hex accepted on read); the `persistence.rs` diff wording; `null` with
epochs off cannot occur on Profile 1. devlog-267 section 3: a note that since #159 the lookup is in
`ConsensusMsgReceiver::receive` and `service.rs` has no `no_committee` stage.

**Mutations of this round** (throwaway worktree, never committed):

| Mutation of a production line | Test that fails |
| --- | --- |
| The service turns a `Views` range into `Fixed` before `receive` | `a_views_committee_reaches_the_receiver_through_the_service` |
| `Committees::for_view` ignores the range | same |
| `Profile1Config::consensus_config()` gives the validators in reverse order | `the_genesis_set_main_builds_passes_the_snapshot_check` |
| `profile1_snapshot_names_genesis_set` does not compare f | same |
| `refuse_profile1_foreign_snapshot_set` skips the check on Profile 1 | same |

**Checks.** `cargo test -p n42-consensus -p n42-node -p n42-node-bin -p n42-network -p n42-mobile-ffi`: 1618
passed, 0 failed, 25 ignored. `cargo clippy --all-targets -- -D warnings`: clean. rustfmt on the touched files
adds no diff over main.

**Tests-only proof against 563a454f, whole branch.** `git diff 563a454f --stat` has 15 files: test data (3),
documentation (6, with the README), two test files (`tests/profile1_am46.rs`, `committed_rpc/tests.rs`, the
`#[cfg(test)] mod tests` of `committed_rpc.rs`), the C header and four Rust sources:

| File | Where the diff is |
| --- | --- |
| `n42-consensus/src/protocol/state_machine.rs` | `#[cfg(test)] mod tests` opens at line 2602 on both sides and runs to the end of the file; the lines up to it are identical; the first hunk is at 8330 |
| `n42-network/src/service.rs` | one hunk, 137 added lines at 9281, inside `#[cfg(test)] mod view_report_tests` (8606 to 9498, the end of the file) |
| `bin/n42-node/src/main.rs` | one hunk, 70 added lines at 5690, inside `#[cfg(test)] mod profile1_snapshot_set_tests` (5604 to 5760) |
| `n42-mobile-ffi/src/signed_record.rs` | every changed line is a `//!` or `///` line |
| `n42-mobile-ffi/include/n42_mobile.h` | every changed line is a comment line |

Nothing under `patches/`, `vendor/` or `scripts/`. The two compiled side effects of section 5 apply unchanged.
