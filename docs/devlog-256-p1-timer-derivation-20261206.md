# devlog-256: Profile 1 — effective pacemaker timers derived from the genesis (2026-12-06)

Coordinator ruling (2026-12-06, all three clients; n42-rs writes the AM
amendment text and the shared vectors):

    base_eff = max(base, ceil(3·I/2))
    max_eff  = max(max, 5·base_eff)

with `I = blockIntervalMs`, `base = baseTimeoutMs`, `max = maxTimeoutMs` from
`config.hotstuff`. They replace base and max wherever the pacemaker uses them.
The genesis bytes and hash do not change: no config key, flag or environment
variable. Chain 94 (I = 8000, base 6000, max 30000) runs 12000/60000.

Background: `/data/n42-build/audit-notes/devnet/chain94-timers-n42-26.md`
(sections 3.4 and 3.5). The view timer is armed at view entry. A view entered
by a commit waits about `8 s − d` for its slot (A17) and commits `d′` later,
so it needs `8 s − d + d′` on its timer. That is more than 6 s, so the second
view of every tenure timed out and the TC skipped to the next tenure: one block
and one TC per tenure. At 12 s the margin is `d′ − d < 4 s`.

## 1. Design

- One function, `n42_chainspec::profile1::profile1_effective_timeouts(I, base,
  max) -> (base_eff, max_eff)` (`crates/n42-chainspec/src/profile1/config.rs`),
  and the method `Profile1Config::effective_timeouts`.
- `Profile1Config::consensus_config` (the only way a Profile-1 genesis reaches
  the runtime `ConsensusConfig`) now puts the effective pair into
  `base_timeout_ms`/`max_timeout_ms`. From there they reach `Pacemaker::new`
  through both engine constructions in `bin/n42-node/src/main.rs`
  (`ConsensusEngine::with_recovered_state_and_vote_log`, the restored and the
  fresh start). So every pacemaker use reads them: `timeout(c)` and its cap,
  the first timer after a restart (constructor and `enter_live_at_start`,
  with the recovered `c`), the AM42 rejoin reset to base (`enter_live`), the
  pinned P1 base, and the armed timeout the view-cert schedule reads.
- `Profile1Config.base_timeout_ms`/`max_timeout_ms` keep the genesis values;
  the AM39 digest and every genesis check still read them.
- Arithmetic: `ceil(3·I/2)` is computed as `I + ceil(I/2)`, saturating in u64;
  `5·base_eff` saturates too. `I = 0` gives `base_eff = base`. On Profile 1
  all three values are >= 1 and `max >= base` (from_hotstuff), and
  `max_eff >= 5·base_eff >= base_eff` holds.
- One start-up log line, the shared normative text: info level, target
  `n42::cli`, message "HotStuff Profile-1 view timer", fields
  `genesisBaseTimeoutMs`, `genesisMaxTimeoutMs`, `blockIntervalMs`,
  `baseTimeoutMs` (effective), `maxTimeoutMs` (effective), decimal ms. It
  replaces "consensus config from the Profile 1 genesis" and is logged once,
  only on Profile 1. On chain 94 / 4352 it reads 6000/30000/8000/12000/60000;
  the values are the table test's first row (the line itself is in the binary
  and has no test of its own).

## 2. Scope: Profile 1 only

Native (non-P1) chains do not have the same I. Their `ConsensusConfig` comes
from `N42_CONSENSUS_CONFIG`, `dev()` or `dev_multi()` with
`slot_time_ms = 8000`, but the orchestrator's slot pacing reads
`N42_BLOCK_INTERVAL_MS` (default 0, no pacing;
`crates/n42-consensus-service/src/orchestrator/mod.rs`, slot_time_ms), not
`ConsensusConfig.slot_time_ms`. Applying the rule there would turn the
single-validator dev config (4000/8000) into 12000/60000 for a node that does
not pace at all, and it would override `N42_BASE/MAX_TIMEOUT_MS`, which the
native lines keep. The ruling is written for Profile 1 (chain 94), so it is
applied only there; the coordinator decides on the native chains.

## 3. AM45 text and shared vectors

n42-26 implements AM45 as finalized on n42-rs main 3394eb34d (vectors
unchanged from d834ac440). Back-off rows are normative only for armable
timers (<= 86,400,000 ms); `base-saturates-5x` is derivation-only, and the
vector test checks only its effective pair.

Open point (AM45 item 2 / AM33 (a)): the standard text says the first timer
after a restart is `base_eff`, then `timeout(c)`. n42-26 arms the restored
view with `timeout(c)` for the recovered `c` (constructor and
`enter_live_at_start`, e2156ae8, devlog-243, "aligns n42-26 with the other two
clients"). For c = 0 and 1 (g = 2) the two agree. This PR does not change
that rule: it only feeds it `base_eff`/`max_eff`. Whether the restart timer
goes back to `base_eff` is left to the coordinator, as a separate change.

The ruling became AM45 (n42-rs d834ac440, `docs/MIXED_PRODUCTION_STANDARD.md`,
"Amendment AM45"). The implementation matches its items 1-4: `ceil(3I/2)` and
`5·base_eff` computed exactly and saturated to `2^64 - 1` (here `I + ceil(I/2)`
with a saturating add and a saturating multiply, which give the same value),
`I = 0` keeps the base, applied to every pacemaker use, genesis and AM39
digest on the raw values. Item 5 (the start line) is being corrected to the
coordinator's text, which this PR follows (section 1).

Vectors: `crates/n42-consensus/testdata/profile1/rs/AM45/` holds n42-rs's
`vectors.json` (SHA-256 `8c3c3ed2...27b6f825`) and `SHA256SUMS`, byte-exact,
with a PROVENANCE.md. `crates/n42-consensus/tests/profile1_am45.rs` checks the
sha, every one of gov5's 8 cases and the 15 named cases against
`profile1_effective_timeouts`, and the 5 back-off rows (`g` and `timeout(c)`
for c = 0..10) against `Pacemaker::with_committee_size(base_eff, max_eff, n)`.
All 28 pass.

With the formula, `max_eff` is lifted whenever `max < 5·base_eff`, also when
`base >= 1.5·I`. AM22's 8 s genesis (V1 `genesis_8s.json`, 8000/24000/96000)
runs 24000/120000. The rule is a no-op only when `base >= ceil(1.5·I)` and
`max >= 5·base`.

V7 (`crates/n42-consensus/testdata/profile1/gov5/V7/`): gov5 regenerated
`leader_schedule.json` on `origin/fix/p1-timer-floor` e5f2115c. Its second
profile (V1 `genesis_8s.json`) now reports `maxTimeoutMs` 120000; the standard
genesis profile (6000/30000, I = 500) is unchanged. Copied byte-exact with its
README.md (sha256 `74b20675...c16757` and `088e72c7...b2319a`, recorded in
PROVENANCE.md and `SCHEDULE_SHA256` in `tests/profile1_v7.rs`).
`v7_profiles_are_profile_1s` now also checks that the vector's timers equal
`Profile1Config::effective_timeouts()` and the node's `consensus_config()` for
that genesis. AM33's vector is unaffected.

## 4. Tests

- `n42-chainspec` `profile1::config::tests::effective_timeouts_table`: the
  table, including (8000, 6000, 30000) → (12000, 60000), (8000, 24000, 96000)
  → (24000, 120000), (8000, 24000, 120000) unchanged, odd I rounding up,
  I = 0, and saturation at u64::MAX.
- `...::effective_timeouts_never_lower_and_cover_one_and_a_half_slots`: the
  invariants over a grid.
- `n42-consensus` `protocol::state_machine::tests::profile1_derived_timers_by_c_and_after_restart`:
  n = 4 (g = 2), c = 0..8 → 12, 12, 24, 24, 48, 48, 60, 60, 60 s, both as
  `timeout(c)` and as the first timer after a restart with that `c`
  (`with_recovered_state` + `enter_live_at_start`).
- `...::profile1_slot_paced_tenure_commits_every_view_under_the_derived_timers`:
  a P1 engine (n = 4, T = 8) follows leader 1's tenure (views 8..15) on a
  virtual clock. The tenure starts on a TC 2 s before its first slot, each
  block is proposed at its 8 s slot and commits after d = 500, 3000, 200,
  2900, 1000, 3000, 100, 2500 ms; the next view is entered at that commit. A
  view times out if its commit lands at or after entry + the engine's armed
  timer. With the derived 12000/60000, all 8 views commit and the engine
  reaches view 16 with c = 0 throughout. Mutation check in the same test: with
  the genesis values (6000/30000, the derivation before the ruling) view 8
  commits and view 9 times out.

Existing tests: none encoded the old effective values through
`consensus_config()` (`profile1_vectors.rs` checks the raw `Profile1Config`
fields, which are unchanged). The AM33 vector tests drive the pacemaker with
explicit base/max and are unchanged. Updated: `profile1_v7.rs` (new V7 sha,
plus the effective-timer check above).

Results (debug, `taskset -c 128-191`), all green:

| Crate | Target | Passed (ignored) |
| --- | --- | --- |
| n42-chainspec | lib | 41 |
| n42-chainspec | profile1_am39 / profile1_env_allowlist / profile1_vectors | 10 / 7 / 16 |
| n42-consensus | lib | 415 |
| n42-consensus | bin n42-verify-commit | 5 (2) |
| n42-consensus | chain94_committee_evidence / chaos_7node / integration_test | 2 / 12 / 67 |
| n42-consensus | performance_bench | 0 (5) |
| n42-consensus | profile1_am33 / profile1_am45 / profile1_v7 / qc_adopt_cold_start | 3 / 2 / 6 / 2 |
| n42-consensus-service | lib / includability_property / p1_includability_vectors / profile1_v6 / view_entry_journal | 540 (7) / 4 / 4 / 20 / 9 |
| n42-node | lib | 369 (12) |
| n42-node | 26 integration targets | 117 (4) |

`cargo clippy -p n42-chainspec -p n42-consensus -p n42-consensus-service
-p n42-node -p n42-node-bin --all-targets -- -D warnings`: clean.

## 5. Follow-up

- gov5 and n42-rs make the same change; switch every member of chain 94 in
  one window (f + 1 members on 6000 drag the fleet back into one timeout per
  tenure, audit note section 2.1).
- Native chains: coordinator decision.

## 6. Timeout repeat every base (coordinator ruling, all three clients)

Rule: while a view has no TC, a member re-sends its Timeout for that view every
`base_eff` (12 s on chain 94), independent of the back-off. The back-off governs
only the timers of the next views.

Before: after the first expiry `on_timeout` counted the timeout (`c + 1`) and
re-armed the view with `arm_view_timer` = `timeout(c + 1)`. Every repeat
(phase `TimedOut`, `crates/n42-consensus/src/protocol/timeout.rs`) re-armed
`timeout(c)` again. So the repeat interval grew with the back-off: 48 s at c = 4
on chain 94's derived timers.

After: both re-arms in the view the node has timed out in (after the first
expiry, and in the repeat branch) go through
`ConsensusEngine::arm_timeout_repeat_timer`. On Profile 1 it arms
`Pacemaker::reset_for_timeout_repeat`, which is exactly `timeout(0)` =
`base_eff` (the base is pinned on P1). The other lines keep `timeout(c)`, as
in section 2. The view's first expiry still follows `timeout(c)`, from view
entry. A repeat does not change `c`: only the first expiry counts. The view
after the TC is armed through `advance_to_view` at `timeout(c)` as before.

Tests:
- `state_machine::tests::profile1_timeout_repeats_every_base_regardless_of_backoff`:
  - P1, n = 4, c = 4: the first expiry is armed at 48 s.
  - After it, c = 5 and the repeat timer is 12 s. Three repeats each send one
    Timeout, keep c = 5 and re-arm 12 s.
  - The TC enters the next view at `timeout(5)` = 48 s.
  - The other lines re-arm `timeout(c)`.
  - Mutation check: with the old `arm_view_timer` in `on_timeout` the test fails
    (repeat 48 s, expected 12 s).
- Updated `n42-consensus-service` `orchestrator::tests::am42_rejoin::live_until_stop`.
  It returned the live view's armed timer and the three restart tests compared
  it with the restart timer. That live timer is now the repeat timer (12 s),
  which the helper asserts. It returns `timeout(c)`, which the restart arms
  (unchanged rule, see section 3).
  - Affected: `crash_after_timer_timeout_restores_the_count_it_raised`,
    `graceful_stop_after_timer_timeout_restores_the_same_count`,
    `crash_after_am42_announce_keeps_the_uncounted_count`.

Results after this change: n42-consensus lib 416, n42-consensus-service lib
540 (7 ignored), the other targets as in section 4; clippy clean.

## 7. Restart announce at once; restart timer kept (coordinator rulings)

Ruling (a): the first timer after a restart stays `timeout(c)` with the
recovered `c` (section 3's open point). n42-26 keeps this deliberately; n42-rs
is reconciling the AM text (AM45 item 2 / AM33 (a) say `base_eff`). Ruling (b):
Profile 1 only, native chains unchanged.

Restart announce: if the vote log shows this member already signed Timeout(v)
for the view it restarts into (`last_timeout_view == v`, restored through
`set_timeout_floor`), it re-sends that Timeout at once on start.

Before:
- The AM42 start entry (`ConsensusService::track_am42` → `run_am42_entry(true)` →
  `ConsensusEngine::enter_live_at_start`) already announced Timeout(v) at once
  when no vote was cast in v. `try_vote_standing_proposal` found nothing votable
  because the watermark blocks votes, so the entry went to `announce_timeout`.
- If the member had voted in v before timing out, the entry returned `Voted` and
  sent nothing. The Timeout went out only when the `timeout(c)` timer fired.
- A standing proposal still executing (`AwaitingProposal`) or a leader that
  builds (`LeaderBuilds`) also skipped it, though E7a allows neither a vote nor a
  build in v.

After (`crates/n42-consensus/src/protocol/rejoin.rs`, `enter_live_with_timer`):
- On a start entry, a journalled Timeout(v) goes straight to `announce_timeout`.
  It signs and sends Timeout(v) for the same view: there is no new signature at
  a higher view, and the journal allows the same view again.
- `c` and the `timeout(c)` timer do not change.
- Returns from catch-up (`enter_live`) are unchanged.

Test: `state_machine::tests::start_entry_resends_a_journalled_timeout_at_once`.
- Restart into view 3 with c = 2, after voting in view 3.
- With the watermark: `TimedOut`, one Timeout(3), c = 2, timer `timeout(2)`.
- Without it: `Voted`, nothing sent.
- Mutation check: without the change the journalled case returns `Voted`.

Results: n42-consensus lib 417, n42-consensus-service lib 540 (7 ignored);
n42-consensus + n42-consensus-service, 17 targets: 1093 passed, 0 failed; clippy
clean.

## 8. Review S1: monotonic vote-log watermarks; announce only at the exact view

Finding (independent review of 3e34147d, treated as a pin blocker):
- `rejoin.rs` tested `timed_out_in(view)`, i.e. `view <= last_timeout_view`.
- The case: the snapshot write failed (`persist_view_change` only logs) and the
  vote log holds Timeout(S) above the restart view V.
- The start entry then signed a new Timeout(V). `FileVoteLog::record_timeout`
  → `record_at` wrote the raw value, so the durable Timeout watermark dropped
  from S to V.
- After a second crash and a TC to V+1, the node could vote in V+1 although it
  had already sent Timeout(V+1). That breaks E7a.

Fix:
1. `FileVoteLog::record_at` (`crates/n42-consensus-service/src/persistence.rs`)
   is monotonic for all four u64 slots. Under the file lock it reads the stored
   value and writes only when the new value is not lower. A lower value is not
   written: the stored one stays and is synced again, with a warning.
   - An equal value is rewritten on purpose: a repeat Timeout retries a record
     whose earlier sync failed.
   - The one intended lowering is explicit: the AM43 floor sentinel
     `VOTE_FLOOR_UNKNOWN` (u64::MAX) is replaced by the floor a view report
     sets (V14-1). After that the floor only rises.
   - No other caller lowers a slot. The engine writes its in-memory watermarks,
     which only rise; CP1 `init_snapshot` refuses a directory that already holds
     `vote_log.bin`; no rollback tool writes the file.
2. The restart announce (`crates/n42-consensus/src/protocol/rejoin.rs`) now
   requires `last_timeout_view() == view`. With a journalled Timeout above the
   restart view, the start entry returns `Silent` and signs nothing. A sync
   brings the node forward. `announce_timeout` also refuses any view below the
   last Timeout (`Silent`), which covers the AM42 leader-behind path.

Tests (each fails on the code before the fix):
- `persistence::tests::vote_log_watermarks_never_go_down`: after a fresh open,
  lower writes to the vote, commit vote, timeout and floor slots leave 9/8/7/6.
  An equal value is rewritten. The floor sentinel is replaced by 5, and a later
  2 does not lower it.
- `state_machine::tests::start_entry_below_a_journalled_timeout_signs_nothing`:
  restart into view 3 with Timeout watermark 5. The start entry and the
  announce both return `Silent`; no Timeout is sent; the watermark stays 5; c is
  unchanged.
- `orchestrator::tests::am42_rejoin::restart_below_the_journalled_timeout_signs_nothing_and_keeps_the_watermark`:
  the same case through the orchestrator start entry with a real `FileVoteLog`.
  No Timeout is sent, and `vote_log.bin` still holds 5.

Nits: N1, the `rejoin.rs` module doc no longer says the base-rate repeat is
deferred to v1.4; N2, the `pacemaker.rs` `armed_timeout` doc names
`reset_for_timeout_repeat`. N3-N6 are left as they are, and so is the restart
timer, per the ruling.

Results: n42-chainspec lib 41, n42-consensus lib 418, n42-consensus-service lib
542 (7 ignored), n42-node lib 369 (12 ignored); the four crates together, 51
targets: 1658 passed, 0 failed, 30 ignored. clippy `-D warnings` is clean on
n42-consensus, n42-consensus-service, n42-node and n42-node-bin.

## 9. Re-review SF1 and N1: no Timeout below the journal on the timer path; R3(a) still pulls

Re-review of b79a9957: no blocker; S1 confirmed fixed. Follow-ups:

- **SF1(a)**: the timer path could still sign below the journal.
  `ConsensusEngine::on_timeout` (`timeout.rs`), with `last_timeout_view > view`
  (a restart below the journal), now re-arms the timer at the repeat interval
  (base on P1) and returns. It signs and emits nothing, `c` stays, and it logs
  once at debug. The phase is marked timed out, so the view is treated as left
  and no proposal comes from it. This happens before the repeat branch and
  `give_up_view`, so "never a Timeout below one already signed" now also holds
  on the timer path.
- **SF1(b)**: the start entry for that case now returns the new
  `RejoinEntry::BelowJournalledTimeout` instead of `Silent`.
  `run_am42_entry` (orchestrator `rejoin.rs`) treats it like `TimedOut` at
  start and calls `view_cert_on_start_timeout`, so a stale-snapshot node still
  asks its peers for certificates (R3(a)). `announce_timeout` keeps returning
  `Silent` in that case.
- **N1**: `record_at` writes the floor sentinel `VOTE_FLOOR_UNKNOWN` only over 0
  or the sentinel, never over a real floor.

Tests (each fails on the code before the change):
- `state_machine::tests::start_entry_below_a_journalled_timeout_signs_nothing`,
  extended:
  - the entry returns `BelowJournalledTimeout`;
  - three timer expiries send no Timeout, keep c = 2 and re-arm 12 s;
  - the watermark stays 5.
- `orchestrator::tests::view_cert::r3a_restart_below_the_journalled_timeout_still_asks`:
  a restart into view 10 with Timeout watermark 12 signs nothing, and the
  connected members 0, 2 and 3 are asked for view 10.
- `persistence::tests::vote_log_watermarks_never_go_down`, extended:
  `VOTE_FLOOR_UNKNOWN` written over the real floor 5 is refused.

Results: the four crates, 51 targets: 1659 passed, 0 failed, 30 ignored. Libs:
chainspec 41, consensus 418, consensus-service 543 (7 ignored), node 369
(12 ignored). clippy is clean.

## 10. Re-review of 4a8a987b: the timer guard is Profile 1 only

The `on_timeout` guard from section 9 applied on every chain. Native and gov5
lines have no view-cert R3 pull. After a whole-set restart below the journal,
nobody there would sign Timeout(V), no TC would form, and the chain would stall
for good. The guard is now gated on `vote_rules.profile1`, the same condition
as the AM42 and R3 paths. Native lines keep re-signing as before, and with the
monotonic vote log (section 8) their watermark still does not drop.

Test: `state_machine::tests::native_timer_below_a_journalled_timeout_still_signs`
covers a native engine at view 3 with journal 5. Its timer expiry signs one
Timeout(3) and counts c = 1. It fails without the gate.

Results: n42-consensus and n42-consensus-service together, 17 targets: 1098
passed, 0 failed. clippy is clean. The re-review nits N1 and N2 are left as
follow-ups.
