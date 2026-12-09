# devlog-259: Profile 1 slot-anchored view timer (AM46)

Date: 2026-12-08. Base: main 104df49c. Ruled text: AM46 draft 3 (`am46-slot-anchored-timer-draft3.md`,
sha256 96410c09…4275). Shared vector: n42-rs 7326895c9 `testdata/profile1/AM46/vectors.json` (sha256 dce13f65…8aa3; it replaced 6c1926c70,
dc8b2125…44ba, which replaced 62a56f961, f469f712…94c0).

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

- [x] Anchor, derivation, restart arm, unanchored arms, start record, vectors (rs 7326895c9).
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

## 7. Rulings M1 and gap 2 (n42-52, 2026-12-09)

This follow-up is on branch `fix/am46-view1-and-f1-join`, off `ca59e51f`. #150 itself is not changed.

- **M1: view 1 on a fresh genesis is anchored.** It follows the same rule as every other view, with P = G (sP = 0) and
  no special case.
  - The start already armed view 1 as `anchor + base_eff`: `restore_timeout_count` calls `arm_restart_timer`, and with
    c = 0 that equals the entry arm. P = G and an unknown header (P = 0) both give sP = 0.
  - The orchestrator then overwrote that arm, which was the defect:
    - the leader's start-up quorum re-check at view ≤ 1 called `pacemaker_mut().reset_for_view(view, 0)`, giving
      `now + base_eff`;
    - the warmup floor called `extend_deadline(warmup)`.
  - Both calls now go through the engine:
    - `rearm_startup_recheck_timer(view)`;
    - `extend_startup_warmup(warmup)`.
  - On Profile 1 both are no-ops, so the anchored deadline stands. Other product lines keep the old restart and
    extension.
  - The warmup no-op covers every start view, not only view 1: `initialize_startup_schedule` runs whenever the node
    leads the view it starts in. A Profile-1 leader restarting at view 500 used to arm `anchor + base_eff + warmup`
    and now arms `anchor + base_eff`, the ruled restart arm.
  - `ConsensusEngine::pacemaker_mut()` is removed. Its only other production use, the commit-latency sample, is now
    the narrow `observe_commit_latency`. The orchestrator can no longer arm the view timer directly, so the compiler
    enforces M1 at the two call sites, which no test covers.
- **Gap 2: an f+1 entry that signs a Timeout is unanchored.** This covers entering v through f+1 verified future
  Timeouts where this member signs its own Timeout(v) on joining.
  - The arm is `now + base_eff`, unanchored, the same as for a member that already sent Timeout(v).
  - In code, `advance_to_view` arms `anchor + timeout(c)`. The join's `on_timeout` follows in the same call and re-arms
    with `arm_timeout_repeat_timer`, which gives `now + base_eff`. So the timer the member is left with is already the
    ruled one.
  - The comment at the join in `timeout.rs` now states this. An f+1 entry that does not join (the member already sent a Timeout at or above the view) keeps the entry's arm; a join whose Timeout write fails signs nothing and has the base arm (section 8).
- **Tests.**
  - `am46_view1_on_a_fresh_genesis_is_anchored`:
    - entry G + 3.5 s gives deadline G + 14 s, with P = G and with P unknown;
    - the re-check 2 s later and a 3 s warmup leave the arm and deadline unchanged;
    - the control: off Profile 1 the re-check arms `now + 6000`.
  - `am46_f1_join_that_signs_a_timeout_arms_the_base_unanchored`:
    - n = 7 (quorum 5) and three Timeouts for view 3, so with the join's own Timeout the view holds 4 and no TC forms;
    - the anchored arm would be `+6500 + 6000`;
    - the test asserts anchor delay 0 and `now + 6000`.
- **Vectors.** The copy moves to n42-rs 7326895c9 (sha256 dce13f65…8aa3), which adds a row for each ruling:
  - Anchor row 17, "view-1-fresh-genesis-parent-is-genesis" (entry G + 2.5 s, deadline G + 14 s):
    - the engine driver runs it as the fresh start's arm (`restore_timeout_count(None, None)` at `entryMs`);
    - a start-up re-check 1 s later must leave that arm unchanged.
  - The sixth `unanchoredArms` row, "entry-by-f+1-timeouts-own-timeout-signed" (c = 4, `now + 6000`):
    - the engine driver runs it on a 7-member engine: c TCs, then three Timeouts for `current + 2`;
    - with the vector's n = 4, the join's own Timeout would complete a TC, and the member would enter the view after
      it instead.
  - Row counts are now 17 and 6, both in `tests/profile1_am46.rs` and in the engine tests.
- **Review.** n42-52's independent review of e5d2346d: `/data/n42-build/audit-notes/am46/n42-26-pr153-review-e5d2346d.md`
  (approve with nits). Taken from it: `pacemaker_mut()` removed, the warmup scope stated, stale vector commit names
  and a stale doc comment fixed, and the sixth row's engine test asserts c + 1 after the join.
- **Consequence of M1, as ruled.** A leader still waiting for quorum peers past `anchor + base_eff` times view 1 out.
  - The chain then leaves view 1 by a TC. The next view is `view_after_tc(1)`: view 2 without rotate-on-timeout, and
    view 8 with `rotateOnTimeoutView` ≤ 1 and tenure 8.
  - `N42_STARTUP_DELAY_MS` plays no part on Profile 1: it is not on the V14-4 env allowlist, so the node refuses to
    start with it set, and the warmup is always the 500 ms default.

## 8. A join whose Timeout journal write fails (n42-52, two rulings, 2026-12-09)

- **First ruling.** In the f+1 join, a failed Timeout journal write counts as "no Timeout signed", so the entry stays
  anchored.
  - `on_timeout` re-arms `now + base_eff` before it journals and signs, so a failure left the unanchored arm.
  - Commit 82caed06 implemented the ruling: it took a snapshot of the entry's arm before the re-arm and put it back
    when signing failed.
- **Cost, found in review.** Report: `/data/n42-build/audit-notes/am46/n42-26-pr153-review-9a1d11c6.md`.
  - With the anchored arm restored, the member waits up to `I + timeout(c)` before it retries, and sends nothing
    meanwhile.
  - The wait buys nothing. The in-memory E7a floor is already raised, so the member cannot vote in the view anyway.
- **Refined ruling.** The arm after a failed Timeout journal write is implementation-defined, bounded by `max_eff`,
  with no vectors.
  - n42-26 uses `now + base_eff` and retries. This holds for the f+1-entry join and for a join in a view already
    entered.
  - The snapshot and restore are removed again (`ArmSnapshot`, `arm_snapshot`, `restore_arm`, `f1_join_entry_arm`,
    `f1_join_view`). The code is back to the plain re-arm before signing, the same as an ordinary timer expiry.
- **Precedence, confirmed by the ruling.** Entering a view this member already sent a Timeout in is unanchored
  (section 6), and that wins over the f+1 rule. `arm_entry_timer` arms the base for such a view, and
  `may_join_timeouts` keeps it out of the join.
- **Tests.** All three use a vote log whose Timeout write fails.
  - `am46_f1_entry_join_whose_journal_write_fails_arms_the_base_and_retries`: f+1 entry into view 3.
  - `am46_current_view_join_whose_journal_write_fails_arms_the_base_and_retries`: f+1 Timeouts for the current view,
    whose timer was anchored (delay 6500 ms).
  - Both assert that nothing is sent, the arm is `now + 6000` with anchor delay 0, and the next expiry signs.
  - `am46_timer_expiry_whose_journal_write_fails_still_rearms_the_base`: the ordinary expiry, unchanged.
- **Header and status lines.** The same review's N2: the header and the section 5 status line named 6c1926c70 as the
  current vector. Both now name 7326895c9.
