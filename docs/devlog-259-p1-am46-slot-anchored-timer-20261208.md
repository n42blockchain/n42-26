# devlog-259: Profile 1 slot-anchored view timer (AM46)

Date: 2026-12-08. Base: main 104df49c. Ruled text: AM46 draft 3 (`am46-slot-anchored-timer-draft3.md`,
sha256 96410c09…4275). Shared vector: n42-rs 6c1926c70 `testdata/profile1/AM46/vectors.json` (sha256 dc8b2125…44ba; it replaced 62a56f961,
f469f712…94c0).

## 1. Design decisions

- **Anchor, not a lifted base.** AM45 armed the view timer at entry and lifted `base_eff` to `ceil(3I/2)` to cover the
  slot wait before the next proposal. AM46 moves the slot wait into the anchor instead:
  - `anchor = min(G·1000 + s·I, entry + I)`, with `s = max(sP + 1, ceil((entry + δ − G·1000)/I))` and
    `δ = min(1000, floor(I/4))`.
  - `sP` comes from P's timestamp alone: floor for whole-second `I`, ceil for AM27a.
  - `I = 0` gives `anchor = entry`.
  - With the slot wait in the anchor, the derivation becomes `base_eff = base`, `max_eff = max(max, 5·base_eff)`.
  - Chain 94 runs 6000/30000, so a view's deadline is at most `entry + 14 s`.
- **Which arms are anchored.**

  | Arm | Deadline |
  |---|---|
  | View entry by QC/TC, for a view this member has not timed out in | `anchor + timeout(c)` |
  | Restart: constructor and `restore_timeout_count` | `anchor + base_eff` (the old n42-26 `timeout(c)` restart arm is dropped), `c` kept |
  | Timeout repeats, first-expiry re-arm, announce re-arm | `now + base_eff` (unanchored) |
  | Return from catch-up (`enter_live`) | `now + base_eff` (unanchored) |
  | AM42 start entry (`enter_live_at_start`) | `now + base_eff` (unanchored) |

  The AM42 start entry announces the view at once, as the return from catch-up does. So its arm is item 1 (a)'s
  `now + base_eff`, and the restart's own anchored arm is the one set before that entry.
- **The highQC is the engine's lock.** That is the block a leader of the view builds on. P is that block's header time,
  taken from the remembered Profile-1 / gov5 native header encodings, which the durable header store backs. A missing
  header is P = 0 and arms at once.
- **No flag.** The anchor is installed for every Profile-1 node (`ViewTimerAnchor::system(G, I)` in `bin/n42-node`).
  Other lines install none and keep today's arms.
- **The leader's proposal rule is unchanged** (A17/AM27a, no δ). n42-26's whole-second "stampable" skip in
  `plan_proposal` is out of scope and is a follow-up.

## 2. Implementation

- `n42-chainspec::profile1`:
  - `profile1_effective_timeouts` implements the AM46 derivation. `I` is kept as a parameter.
  - New `profile1_view_timer_guard_ms` and `profile1_view_timer_anchor_ms`, using u128 arithmetic and saturating.
- `n42-consensus::protocol::view_timer_anchor`:
  - `ViewTimerAnchor` holds the grid plus injected lookups for header time and unix ms. `new` takes them explicitly
    (tests); `system` uses the node's own sources.
  - `anchor_now(parent)` returns an `AnchorPoint` (entry, P, anchor) and its delay.
- `Pacemaker`:
  - New absolute-deadline arm (`arm_at`: `now + anchor_delay + duration`), used by `reset_for_view_anchored` and
    `reset_for_restart_anchored`.
  - `armed_anchor_delay()` exposes the delay to tests.
  - `reset_for_view` and `reset_for_timeout_repeat` are the zero-delay cases.
- `ConsensusEngine`:
  - `set_view_timer_anchor`.
  - `arm_entry_timer` is used by `advance_to_view_reserved`.
  - `arm_restart_timer` is used by the constructor and `restore_timeout_count`.
  - A debug line "AM46: view timer anchored" logs the entry time, P and the anchor.
- Start record: the "HotStuff Profile-1 view timer" line gains `viewTimerAnchor = "slot"`.

## 3. Tests

- `tests/profile1_am46.rs` runs every section of rs's vector on the pure functions plus the pacemaker:
  16 anchor rows, 7 derivation rows, 4 restart rows (c = 0/2/4/8) and 4 unanchored arms. It checks the SHA-256 and
  `SHA256SUMS`.
- The same vector runs through the engine's real arms in `state_machine.rs`:
  - `am46_vector_anchor_rows_through_view_entry`: QC entry for c = 0, TC entries for c > 0.
  - `am46_vector_restart_rows`.
  - `am46_vector_unanchored_arms`: repeat, first-expiry re-arm, announce re-arm and return from catch-up, all with the
    anchor installed.
- The slot-paced tenure simulation now runs on the grid:
  - anchored 6000/30000 commits all 8 views;
  - the same base unanchored times out view 9 (mutation check);
  - AM45's 12000/60000 unanchored still passes.
- The chain-94 numbers in the back-off and repeat tests are updated: 6, 6, 12, 12, 24, 24, 30 s.
- AM45 vector test: the derivation cases where AM45 lifted the base are checked against the AM46 pair. The back-off
  rows run on the vector's own pair, since AM45 items 2–3 are unchanged.
- Restart tests (engine and orchestrator `am42_rejoin.rs`) expect the base timer with `c` kept.

## 4. Problems

- The engine has no clock and no headers. Both come in through the injected `ViewTimerAnchor`, and the engine stays
  testable on a virtual clock.
- `rustfmt` on `state_machine.rs`, `config.rs` and `am42_rejoin.rs` reformats unrelated older code. Only the touched
  hunks were formatted.

## 5. Status and next

- [x] Anchor, derivation, restart arm, unanchored arms, start record, vectors (rs 6c1926c70).
- [x] n42-52 ruling: entry into a view already timed out in arms `now + base_eff` (section 6).
- [ ] Follow-up: n42-26's AM27 whole-second "stampable" leader skip in `plan_proposal`; outside this PR.
- [ ] Chain 94 keeps its pin under the FREEZE.
  - AM46 arrives with the next binary upgrade.
  - The cutover bound becomes `T_t <= 14 + 90 = 104 s` (draft 3), to be confirmed against [P] step 2(b) when the
    freeze is lifted.

## 6. Ruling: entering a view this member already timed out in (n42-52, 2026-12-08)

- **The rule.** Suppose this member enters view v by a QC or TC after it has already sent Timeout(v), so its journalled
  Timeout view is at least v. This happens to a stale restart catching up to its journal.
  - The timer is now `now + base_eff`, not anchored, and `c` is unchanged. Before, it was `now + timeout(c)`.
  - `arm_entry_timer` takes this branch on Profile 1 with `reset_for_timeout_repeat`, the same arm as the Timeout
    repeat.
  - Other product lines keep `timeout(c)`.
- **Why.** In such a view the timer only paces re-sends: `on_timeout` signs nothing below the journalled Timeout.
- **Tests.**
  - `am46_qc_entry_into_a_view_already_timed_out_in_arms_the_base_unanchored` (QC entry, then an anchored control
    view).
  - `am46_tc_entry_into_a_view_already_timed_out_in_keeps_c` (TC entry with c = 3, which discriminates against the
    old `timeout(c)` arm).
- **Vector.** rs added the matching `unanchoredArms` row "entry-into-timed-out-view" (c = 4, deadline `now + 6000`,
  anchored would be `anchor + 24000`) at 6c1926c70. The copy is updated, and the row runs in `tests/profile1_am46.rs`
  and through the engine (`am46_vector_unanchored_arms`).
