# devlog-278: AM48 step 3 — the 1.5b restart view and the 1.6 repair (2026-12-09)

Ruling: `AM48-FINAL-lock-below-view.md` (FINAL, sha256 13651b86…8a86; n42-52, 2026-12-09),
sections 1.5b, 1.6, 4, 6, 8 and 10 (step 3 of the implementation order). Main only; not for the
cutover pins.

## 1. Design

```
restart view = max(persisted V, L.view + 1 if L.view > V, C.view + 1 if C.view > V,
                   the highest journalled entry view, lvv, lcvv, tv)
```

- `ConsensusEngine::restore_restart_view` (`crates/n42-consensus/src/protocol/restart_view.rs`)
  computes it on the restored engine and moves the view once, before the first event. It returns a
  `RestartView { persisted, view, source }`; `source` is `Persisted`, `Watermark` (lvv, lcvv or tv),
  `EntryRecord` (the durable `view_entry.bin` record's `enter()`) or `Certificate` (the repair).
- The watermarks and the entry record count as read. L (the higher of the snapshot's lock and
  `locked_qc.bin`) and C (the snapshot's last committed QC) count only when they would move the view
  past what the journals give, and then only after re-verification against the validator set
  governing their view under the node's signing profile, in either domain (a commit-domain QC with
  the zero changes hash). A QC that does not verify returns `Err`: the node refuses to start
  (corruption tripwire, fail closed). A record at or below the view is never re-verified (gov5's
  point 3), so an honest record without commit-domain data starts.
- The repair journals its QC as the entry record before the view moves (F8, section 4) and resets
  the back-off count c (1.6). An entry set by a watermark or by the entry record keeps c. At a tie
  (L.view + 1 equal to the journals' view) the journals win: c is kept and L is not re-verified.
- Entering signs nothing. The restarted view's timer is the AM46a restart arm
  (`arm_restart_timer`), also when the journals moved the view.
- n42-26 refuses a snapshot with `C.view > L.view` or `L.view > current_view` at load
  (`ConsensusSnapshot::validate`, the LOAD tripwire, unchanged), so C is covered by L in practice
  and the only L above V a node can restore is `locked_qc.bin` above the snapshot view (a crash
  between the lock write and the snapshot save). The C term is applied anyway, so the engine runs
  the shared table's C rows.
- No format change (N26 N2).

### Where it runs

`bin/n42-node` restores the engine in the snapshot view as before; `restart_entry_view` (the pin's
"restart at the snapshot view", which ignored the watermarks) is removed. 1.5b runs through
`ConsensusOrchestrator::restore_restart_view` after every orchestrator builder, because the
re-verification needs the signing profile (H2-v4 is set by `with_h2_v4_participant`, gov5 legacy by
`with_gov5_legacy_signing`), and before `run()`. `Err` stops the start with "refusing to start:
AM48 1.5b restart view: …".

A restarted leader still does not propose in a view it voted Round 1 in (its proposal reserves the
Round-1 watermark first) or timed out in (`may_propose`), and not at or below the snapshot view
(AM38 item 9). A restart view set by lcvv alone is not a view this node led (its leader would have
reserved lvv); one set by the entry record is a view it entered by a certificate.

### Considered

- Doing the watermark part in `main.rs` at construction (in `restart_entry_view`) and only the
  repair later: two places for one rule; the entry record is read after construction. One engine
  step after the builders is simpler and is what the CP1 anchor jump already does at `run()`.
- Doing it inside `run()` (`enter_start_view`): a refusal there could not stop the start cleanly.
- The main-only item "startup refusal: R2 watermark v and lock missing or lock.view < v, legacy
  exemptions" (next-pin-issues): the FINAL text does not require it (1.5b keeps the SAVE/LOAD guards
  and adds the repair only). Not implemented; stays recorded.

## 2. Tests

- `protocol::am48_restart_tests` (n42-consensus, real BLS over four validators, every row restored
  with `with_recovered_state_and_vote_log`, the E7a floor and the entry record):
  - the ten restart rows of the shared vote-order table (rs fa0ba9c98, sha256 a1138061…761b),
    inlined with their values, including refuse-to-start for an unverifiable L or C, and no
    re-verification when neither is above V (a forged record starts);
  - V-AM48 1.5b: checkpoint 15 with a vote log at 16 → 16, c kept, restart arm (native and
    Profile 1); L above V verified → L + 1, c reset, `entry:qc:8` journalled, lock unchanged; a tie
    keeps c and does not re-verify; a failed repair entry write refuses and moves nothing; a fresh
    engine stays;
  - section 8, F1: a Round-1 vote, a Timeout, or both in 16 with the persisted view at 15, then
    PrepareQC(15) → no CommitVote(15), through the restore path and on the engine alone (1.5a).
  - Every row checks: nothing signed or sent on entry, lock not above the view, a repaired view
    backed by a durable entry.
- `n42-consensus-service/tests/am48_pin_fixture.rs` (acceptance item 1): the pin-written fixtures
  are restored through the node's restore sequence (snapshot view, merged watermarks, higher lock,
  E7a floor, timeout count, entry record) and then 1.5b; the TODO(AM48 step 3) assertions are
  flipped to the restore path's result. A fourth fixture, `ahead`, distinguishes the pin from 1.5b
  (section 3).

## 3. Fixture `ahead` and the mini-cell

### Fixture 4 (`ahead`)

The pin persists the snapshot on every view change (`persist_view_change`, AM38 item 9), not only on
commits: the journal is ahead of the snapshot only between two fsyncs of one event. A 0.2 ms
poller (vote-log watermarks, then also the entry slot) caught nothing in two 300 s tries. The
pin's own path that leaves the snapshot behind is a failed snapshot write: the pin logs it, keeps
voting and journalling, and only refuses its own production in the unpersisted view (E15).

`cell.sh` case `ahead`: at the victim's snapshot view 44 a directory is created at
`consensus_state.json.tmp` (the pin's `File::create` fails), the victim votes on to lvv 48 (9 failed
writes logged), SIGKILL, directory removed. The pin wrote every file: snapshot 44, lvv/lcvv 48,
tv 45, `locked_qc.bin` QC(48), committed QC 43, entry journal 25 (it lags, as in `kill` and `r2`).
Five consensus files plus SHA256SUMS (sha256 of SHA256SUMS 346f4dfb…6d9); the cell's key scan
(hex and raw test-key secrets) found nothing in the 13 staged files.

The pin restarts at 44: below its own lock and watermarks. 1.5b restarts at 49 (`Certificate`):
QC(48) re-verifies under the H2-v4 identity of the cell genesis (chain 4386, genesis hash
0xf252a755…2a9af1); under the native domain or another genesis the start is refused.
`ahead_fixture_pin_and_1_5b_differ_and_1_5b_is_correct` and
`ahead_fixture_refuses_when_the_lock_does_not_reverify`. A mutant that returns the persisted view
(the pin's rule) fails three of the four fixture tests.

### Mini-cell (not the replay gate)

`/data/n42-build/matrix-n42-26/am48s3cell/run-20261209T210138Z/REPORT.txt`: four fresh test
validators (keys from the rebuilt step-3 `n42-keygen`, deleted by the trap), the pin
`n42-node-pin-675a9448`, ports 31800-31899 on 127.0.0.1, CPUs 176-191. Each case restarts the
victim's consensus copy with NEW_BIN = this branch's release `n42-node` (sha256 46a967ec…055b) and
checks every signing log line against the pin-written watermarks:

| case | pin watermarks (lvv/lcvv/tv), snapshot | NEW_BIN 1.5b | after NEW_BIN | verdict |
|------|-----------------------------------------|--------------|---------------|---------|
| term | 12/12/2, 13 | 13, Persisted | 19/19 | PASS |
| kill | 20/20/2, 21 | 21, Persisted | 27/27 | PASS |
| r2 | 29/29/2, 29 | 29, Persisted | 32/32 | PASS |
| ahead | 48/48/45, 44 | 49, Certificate (lock 48) | 54/54 | PASS |

No R1, R2 or Timeout at or below the pin watermarks in any
case.

## 4. Mutation checks

Each mutant of `restore_restart_view` fails at least one `am48_restart_tests` test: tv dropped;
watermarks dropped; entry record dropped; re-verification ignored; re-verification always
(also at or below V); no entry journalled before the repair; c not reset on a repair; c reset
always; `arm_view_timer` instead of the restart arm; a tie given to the certificate. The pin's
rule (persisted view) fails the fixture tests.

## 5. Not implemented as written / limits

- The startup refusal "R2 watermark v and lock missing or lock.view < v" (next-pin-issues,
  main-only): not in the FINAL text; recorded, not implemented.
- A native commit-domain lock over a validator change (non-zero changes hash) above V cannot be
  re-verified from restored state (the changes hash is not persisted with it): such a start is
  refused. Native locks are prepare-domain QCs in practice.
- The C term is reached only on the engine: the snapshot LOAD guard refuses C > L and L > V in the
  JSON; the durable lock (`locked_qc.bin`) above V is the case nodes meet (fixture 4).

## 6. Next

- Open issue 4 in docs/01 (native R2 with the block journal off): config rule, n42-52's call.
- The replay gate is separate (not this cell).
