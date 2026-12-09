# devlog-268: Profile 1 view timer, amendment AM46a (the slot anchor only guarantees a margin)

Date: 2026-12-09. Base: main 5638e8a8. Ruled text: n42-rs 2b1301613 `docs/MIXED_PRODUCTION_STANDARD.md`,
"Amendment AM46a" (ruled by n42-52 on n42-rs's draft 1, `/data/n42-build/mxam46/AM46-AMENDMENT-DRAFT.md`, with the
comments of gov5 and n42-26 applied). Shared vector: n42-rs 2b1301613 `testdata/profile1/AM46/vectors.json`
(sha256 a5c49ed5…d8ad; it replaced 7326895c9, dce13f65…8aa3). Earlier work: devlog-259 (AM46).

AM46a is the timer of the first pin set after the cutover. It is not in the cutover pin 104df49c (AM45), and AM46
as specified is not activated on chain 94.

## 1. Design decisions

- **The finding.** AM46 armed `anchor + timeout(c)`: the whole timeout after the slot boundary. With
  `base >= 1.5·I` (chain 94: I 8000, base 12000) every view entered by a QC or TC expired up to `I` later than
  under AM45, for no gain. In mxam46 a dead leader cost 23.8-24.0 s in the all-AM46 cell g12-B against 15.5-15.9 s
  in the AM45 cells (rs's numbers; `/data/n42-build/mxam46/26-report.md` has n42-26's).
- **The rule.** With `T = timeout(c)`, integer milliseconds:

      m(c)     = min(T, (T·I + 2·base_eff − 1) / (2·base_eff))      = min(T, ceil(T·I / (2·base_eff)))
      deadline = max(entry + T, anchor + m(c))                      view entry by QC or TC, view not timed out in
      restart  = max(now + base_eff, anchor + m(0))                 whatever c is

  The anchor, δ, `base_eff = base`, `max_eff = max(max, 5·base)` and `timeout(c)` are AM46's. AM46's cap
  `anchor <= entry + I` applies before the `max`. `I = 0` gives `m = 0`.
- **What it gives.**
  - `entry + T <= deadline <= anchor + T`: never earlier than an unanchored timer, never later than AM46.
  - With `base >= ceil(3I/2)` the deadline is `entry + T` exactly. Chain 94 gets the AM45 values, value for value:
    12 / 24 / 48 / 60 s.
  - With `base < 1.5·I` the proposal of the anchored slot has at least `m(c)` to arrive, with no lift of the base.
    On the Profile-1 test geneses (I 8000, base 6000, max 30000) `m` is 4 / 8 / 16 / 20 s for timeouts
    6 / 12 / 24 / 30 s; a view entered at a slot start `t` expires at `t + 12 s` (AM46: `t + 14 s`).
- **Unchanged.** The unanchored arms stay `now + base_eff`: after an own Timeout(v), the f+1 join that signs, the
  return from catch-up, the repeat pacing, and n42-26's arm after a failed Timeout journal write. M1 (view 1 on a
  fresh genesis is anchored) and Gap 2 keep their rulings; an arm that was anchored under them uses the new formula.
- **No flag.** Timers only, liveness only. Nothing on the wire, in the config digest or in a journal changes, so
  AM45, AM46 and AM46a members may run together. The repeat interval is `now + base_eff` on every build, so on a
  base-6000 genesis an AM45 member repeats every 12 s (its lift) and an AM46 or AM46a member every 6 s.
- **Alternative not taken:** a constant `m = ceil(I/2)`. n42-52 ruled the proportional `m(c)`: a fleet that backs
  off because proposals arrive late also gets a larger margin after the slot.

## 2. Implementation

- `crates/n42-chainspec/src/profile1/config.rs`
  - `profile1_view_timer_margin_ms(timeout_ms, block_interval_ms, base_eff_ms)`: the product in u128, `div_ceil`,
    capped at the timeout. `I = 0` gives 0; a zero base gives the cap.
  - `profile1_view_timer_deadline_ms(entry, anchor, timeout, I, base_eff)`: the `max`, saturating.
  - `profile1_view_timer_anchor_ms` is untouched (the cap is inside it, so it is applied before the `max`).
- `crates/n42-consensus/src/protocol/pacemaker.rs`
  - New `SlotAnchor { delay, block_interval_ms }` (`SlotAnchor::NONE` for an unanchored arm), exported from
    `protocol`.
  - `reset_for_view_anchored` and `reset_for_restart_anchored` take a `SlotAnchor`. `arm_at` arms
    `now + max(duration, anchor.delay + m)`.
  - New accessors `armed_margin()` and `armed_deadline_delay()`. `armed_timeout()` is still `timeout(c)` and
    `armed_anchor_delay()` still `anchor − entry`.
- `crates/n42-consensus/src/protocol/state_machine.rs`: `view_timer_slot_anchor` (was `view_timer_anchor_delay`)
  returns the `SlotAnchor`; `arm_entry_timer` and `arm_restart_timer` pass it on. Every arm is still made by the
  engine.
- `crates/n42-consensus/src/protocol/view_timer_anchor.rs`: `block_interval_ms()` accessor; module text.
- `bin/n42-node/src/main.rs`: the start record logs `viewTimerAnchor = "slot-margin"` (was `"slot"`). It is a log
  value only.
- Vectors: `testdata/profile1/rs/AM46/{vectors.json,SHA256SUMS}` replaced by the copy of 2b1301613;
  `PROVENANCE.md` rewritten.

## 3. Tests

- **Vector, pure functions** (`crates/n42-consensus/tests/profile1_am46.rs`, 9 tests):
  - `am46_anchor_rows`: the 17 anchor rows against `am46aMarginMs`, `am46aDeadlineMs` and `am46aTerm`. AM46's
    `deadlineMs` is still checked, as `anchor + timeout(c)`.
  - `am46a_rows` (75) and `am46a_restart_rows` (15): deadline, margin, anchor, the winning side of the `max`, and
    the two bounds.
  - `am46a_margin_rounding_and_caps`: the 7001 ms slot (3501, 7001, 14002, 17503), `I = 0`, `base < I/2`,
    saturation, and `m(0) = ceil(I/2)`.
  - `am46a_g6_steps`: 6 / 12 / 24 / 30 s with margins 4 / 8 / 16 / 20 s; the anchor term wins on the first two.
  - `am46a_properties`: both bounds and "deadline at least `m` after the anchor" over 7 shapes, c = 0..15, entry
    offsets through two slots (1 ms steps at the boundaries and around `boundary − δ`) and three parents. On the
    three shapes with `base >= ceil(3I/2)` it asserts `deadline == entry + timeout(c)`. It also drives the
    pacemaker's arm on the chain-94 shape with the anchor delay at the cap.
- **Vector, through the engine** (`state_machine.rs`):
  - `am46_vector_anchor_rows_through_view_entry`: now AM46a's fields.
  - `am46a_vector_rows_through_view_entry`: the 75 rows, entered by a Decide (c = 0) or by the c-th TC.
  - `am46a_vector_restart_rows`: the 15 rows at c = 0, 1, 4, 9.
- **Existing tests whose expected deadlines changed**, all because the anchored arm is now
  `max(entry + T, anchor + m)` instead of `anchor + T`:

  | Test | Before | Now |
  |---|---|---|
  | `am46_vector_anchor_rows_through_view_entry`, `am46_anchor_rows` | the rows' `deadlineMs` | the rows' `am46aDeadlineMs` |
  | `am46_vector_restart_rows` | the rows' `deadlineMs` (`anchor + base_eff`) | `max(restart + base_eff, anchor + m(0))`, computed from the row's anchor |
  | `am46_qc_entry_into_a_view_already_timed_out_in_arms_the_base_unanchored` (control view) | 1700000814000 | 1700000812000 |
  | `am46_view1_on_a_fresh_genesis_is_anchored` | G + 14 s | G + 12 s |
  | `run_slot_paced_tenure` (helper) | `entry + anchor delay + timeout` | `entry + armed_deadline_delay` |

  `am46_vector_unanchored_arms` keeps its values and gains a check that the arm is not AM46a's anchored deadline
  either. The failed-journal tests still read an anchor delay of 6500 ms before the failure; that accessor did not
  change.
- **Mutations** (each in a throwaway worktree, then reverted):

  | Mutation | Failing tests |
  |---|---|
  | The pacemaker drops the `max` (AM46 again: `anchor + T`) | 6 engine tests: both `am46a_vector_*`, the anchor and restart rows, the control view, view 1 |
  | The pacemaker arms `entry + T` only | the same 6 and `profile1_slot_paced_tenure_commits_every_view_under_the_anchored_timers` |
  | Constant `m = ceil(I/2)` | `am46a_vector_rows_through_view_entry`, `am46_vector_anchor_rows_through_view_entry` |
  | Floor in place of the ceil | those two and `am46a_vector_restart_rows` |
  | No cap on the anchor | `view_timer_anchor_bounds`, `am46_anchor_rows`, `am46a_rows`, `am46a_restart_rows`, `am46a_properties`, and three engine vector tests |
  | The restart arm uses `timeout(c)` | `am46a_vector_restart_rows`, `am46_vector_restart_rows`, `restart_arms_the_base_timer_whatever_the_persisted_count` |

  The first four and the last ran with cargo's fail-fast, so the pure-function tests in `profile1_am46.rs` did not
  run after the library tests failed; only the cap mutation ran with `--no-fail-fast`.

## 4. Problems met

- **The highQC of the test engine.** After TCs alone the engine's highQC is the genesis QC, whose block hash is
  zero, and the anchor then takes P = 0. The rows "after a commit at a slot start" at c > 0 need a real parent, so
  the new engine tests commit one view first and send the other members' Timeouts with the engine's highQC
  (`am46a_time_out_view`); a genesis highQC is refused once the lock has advanced.
- **rustfmt.** Running rustfmt on the touched files reformatted unrelated code in them and in sibling modules. I
  kept only the hunks of this change.

## 5. Status

- [x] Rule in the pacemaker and the engine; no flag.
- [x] Vectors of n42-rs 2b1301613 vendored; all sections run, through the pure functions and the engine.
- [x] Properties, rounding and G6 steps tested; mutations checked.
- [x] clippy `--all-targets -D warnings` on n42-chainspec, n42-consensus, n42-consensus-service, n42-node-bin: clean.
- [x] Tests of n42-chainspec, n42-consensus, n42-consensus-service: 1224 passed, 0 failed.
- [ ] Local CI on the head, independent review, n42-52's sha.
- [ ] No node run yet: the start record's new value and the timers on a live cell are untested.

## 6. Next

- Acceptance cells (AM46a item 7): G12 all-AM46a with failover of about 16 s; G6 all-AM46a with 0 steady-state
  timeouts; one mixed AM45 / AM46 / AM46a cell.
- The pin set after the cutover carries AM46a together with AM42 and the other post-cutover items.
