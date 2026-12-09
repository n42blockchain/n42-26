# devlog-270: Profile 1 follow-ups, tests and documentation only

Date: 2026-12-09. Base: main e404ff9a (with #154, #155, #156, #157, #158 and #136). Branch
`test/p1-followups-20261209`.

The coordinator pre-approved "tests-class" follow-ups of the reviews of #155, #158, #159 and #136. This change
touches no production line: test modules, `tests/` files, test data, documentation and doc comments only
(section 5 gives the proof). Items that would have needed a production change, or code that is not on main yet,
are left out and listed in section 4.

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
| `anchoredWouldBeMs` of the six `unanchoredArms` is AM46a's anchored deadline | Compared with `profile1_view_timer_deadline_ms` at the same instant and `c`, in the integration test and in the engine test; the engine's arm must differ from it |

One detail in the engine test `am46_vector_unanchored_arms`: the f+1 row runs on seven members (with four, the
member's own Timeout completes a TC), so its engine has back-off group 3, while the vector's value is on its
constants (n = 4, g = 2). The comparison with `anchoredWouldBeMs` therefore uses a pacemaker built on the
vector's constants, not the engine's.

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

- **#159 review N3, N4 and the devlog corrections of its check 7** (devlog-269: four writers, the key encoding,
  two wordings; devlog-267 section 3). #159 (f314143a) is not in main e404ff9a: `devlog-269`, the snapshot check
  and the service's `Committees` pass-through do not exist on this base, and devlog-267 section 3 still
  describes the code that main has. They belong on #159's branch or in a follow-up after it merges.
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

- Tests-only proof: `git diff e404ff9a --stat` lists test data, two `tests` files, documentation, and two source
  files with a test module or doc comments. `state_machine.rs`: every hunk is below the `#[cfg(test)] mod tests`
  line. `signed_record.rs`: every changed line is a `//!` or `///` line. `n42_mobile.h`: comment lines only.

## 6. Follow-ups

- #159's N3, N4 and devlog corrections, after #159 is on main.
- The `main()` wiring of the hub switch, if the branch is extracted into a function.
