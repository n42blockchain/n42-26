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
tv 45, `locked_qc.bin` QC(48), committed QC 43, entry record QC(47) (enters 48). (Corrected in
section 7: an earlier version read the record's sequence number, 25, as its view.)
Five consensus files plus SHA256SUMS (sha256 of SHA256SUMS 346f4dfb…6d9); the cell's key scan
(hex and raw test-key secrets) found nothing in the 13 staged files.

The pin restarts at 44: below its own lock and watermarks. 1.5b restarts at 49 (`Certificate`):
QC(48) re-verifies under the H2-v4 identity of the cell genesis (chain 4386, genesis hash
0xf252a755…2a9af1); under another genesis the start is refused (section 7: under the native
domain it now starts at the journals' 48).
`ahead_fixture_pin_and_1_5b_differ_and_1_5b_is_correct` and
`ahead_fixture_refuses_under_another_genesis_and_falls_back_on_native`. A mutant that returns the persisted view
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
  re-verified from restored state (the changes hash is not persisted with it). Superseded by
  section 7: it is missing data and the node starts.
- The C term is reached only on the engine: the snapshot LOAD guard refuses C > L and L > V in the
  JSON; the durable lock (`locked_qc.bin`) above V is the case nodes meet (fixture 4).

## 6. Next

- Open issue 4 in docs/01 (native R2 with the block journal off): config rule, n42-52's call.
- The replay gate is separate (not this cell).

## 7. Review of #170 at e94cf39b (n42-52 rulings on HIGH-1, MEDIUM-1, MEDIUM-2, LOW)

Review notes: `/data/n42-build/audit-notes/n42-26-pr170-review-e94cf39b.md`.

### HIGH-1 and MEDIUM-2: missing data does not refuse the start

- The problem: a native chain with epochs (membership not fixed) restored in the last view of an
  epoch with `locked_qc.bin` in the next, unstaged epoch had no governing set at restart
  (`known_validator_set_for_view` = None), and the start was refused. An honest node reaches this
  with a crash between the lock write and the snapshot, or failed snapshot writes (fixture 4).
  The same happened for a native CommitQC lock over validator changes (non-zero changes hash, not
  restored).
- The fix, option (b) as ruled: such an L or C is missing data. It does not count; the restart view
  is the journals' max(V, lvv, lcvv, tv, entry); WARN with the reason; `RestartView::missing_data`
  carries the skipped view (logged by the node).
  - Set unknown at restart → missing data, on every profile.
  - Native profile, bitmap well-formed against the known set, signature fails in the prepare and
    the zero-changes commit domain → missing data (cannot be told from a commit QC over changes).
- Still refused, as FINAL 1.5b requires ("does not verify, refuse to start"): a bitmap that does
  not fit the known set (length, quorum, indices, AM34) on every profile, and a failed signature
  under H2-v4 or gov5 legacy, whose commit domain is always the zero hash, so the check is complete.
  Plus the non-verification refusals (LOW-2 below).
- Option (a), carrying the current set across an unstaged boundary, was not taken: with a lagging
  snapshot a staged transition written after it is lost, so the carried set is not exact.
- The write order does not give lcvv >= L.view: `persist_before_commit_vote` writes the lock before
  lcvv, and `advance_durable_lock_on_commit` writes a CommitQC lock with no commit vote. When such a
  lock is missing data the node can start one view below it (the pin's behaviour for that term):
  the lock is kept and enforced, the next certificate moves the view
  (`native_unstaged_epoch_lock_above_every_journal_starts_below_it`).
- Tests: the shared table under H2-v4 (all ten rows as the table has them) and on native (the two
  unverifiable rows start at the journals with `missing_data`); native lock QC(31) in the unstaged
  epoch 1 (length 30) starts at lvv 31 (the reviewer's probe); the same in the current epoch is
  repaired to 29; native commit-domain lock with changes hash 0x07… starts at 8; a malformed bitmap
  refuses on native. Mutations, each caught: unknown set refuses; native signature failure refuses;
  bitmap check removed; missing data on every profile; a missing-data term counted.
- The fixture test now builds the epoch manager as the node does for the cell genesis (epoch length
  21, fixed membership, the epoch of the snapshot view).

### MEDIUM-1: the entry record

The fixture test read `ViewEntryLoad::best.1` (the slot sequence number) as the entry view. It now
takes the engine's `durable_entry_enter()` after `restore_view_entry` (what 1.5b reads) and asserts
the record itself: term QC(11) → 12, kill QC(19) → 20, r2 QC(28) → 29, ahead QC(47) → 48. The pin's
entry journal does not lag (`ensure_view_entry_durable` before every signature).

### LOW-1: the cell checker sees leader signatures

`cell.sh` now also checks "proposal view reserved durably view=" (the leader's own Round-1, as R1),
the am35 "commit vote released after durable lock view=" and "casting the held leader commit
self-vote view=" (as R2), and that the "AM48 1.5b restart view … restart_view=" line is logged once
and is at or above every pin watermark. Replayed on run-20261209T210138Z: all four PASS (ahead: two
proposals, 49 and 53); with the watermarks raised to 60 it reports FAIL.

Rerun with the review build (sha256 4a827916…bc07): `run-20261209T213816Z/REPORT.txt`, term, kill,
r2 and ahead PASS with the extended checker. ahead: snapshot 48, lvv/lcvv 52, tv 49, lock QC(52) →
restart 53 (Certificate, `missing_data=None`), two proposals, no signature at or below 52.

### LOW-2: every path that refuses the start

1. a lock or committed QC above V that would move the view, with a bitmap that does not fit the
   known set, or a failed signature under H2-v4 / gov5 legacy (the tripwire);
2. the repair's entry write fails (F8: the view does not move; the disk takes no vote log either);
3. the output channel is full when the view moves (`reserve_view_advance`; the channel is fresh at
   start).

Not refused (start, logged): set unknown; native signature failure with a well-formed bitmap.

## 8. AM50: a lock that cannot be checked (supersedes the fallback of section 7)

Ruling: `AM50-FINAL-unverifiable-lock-restore.md`, sha256
a5fa0323db1efdea87fd799b790a24cd6ed31f412794aa85ad6b494b12a7f816 (n42-52, option B; amends AM48 FINAL
1.5b). The section-7 fallback (skip the term, start at the journals' max, possibly one view below the
lock) is replaced: it broke AM48's invariant lock.view <= view (AM50 item 8, option A).

n42-52's four points (2026-12-09), as relayed:
1. View: enter max(V, lvv, lcvv, tv, entry view, L.view + 1), entry journalled before anything else,
   signing nothing.
2. Lock: KEEP L as the node's lock for the vote rule. Mark it "unverified at restore": NOT treated as
   a held/verified certificate by any adoption or gossip path (no "already verified" shortcut, no
   jump for others on it); re-verified the first time its set becomes known; if that later check
   FAILS, the node stops with an ERROR (corruption).
3. Own Timeout high_qc may carry it (receivers verify); own proposals must not use it as justify
   until verified.
4. WARN with the reason, a counter (metric), and tests for each of the two cases plus "set becomes
   known later → verified → mark cleared" and "→ fails → stop".
On C: an uncheckable C keeps AM48 1.5b as adopted (it does not set the view), WARN, and is kept out
of every adoption and gossip path until verified, with the same marking as L.

### Implementation (`protocol/restart_view.rs`)

- One check (`check_restored_qc`), shared by the restore and the re-check (item 3a: "keyed on the
  same lookup"): the set of the QC's view from `known_validator_set_for_view` (None: uncheckable,
  case 1); the bitmap against it (misfit: FAILED); the signature in the prepare domain, then the
  commit domain with the zero hash (H2-v4 / gov5 legacy: a failure is FAILED, item 6); on native
  then the changes hash cached for the QC's block (`pending_changes_hashes`): present → checked
  with it (verified or FAILED), absent → uncheckable (case 2).
- Restore: L uncheckable → view L.view + 1 (`RestartViewSource::UnverifiedLock`), QC journalled as the
  entry record first, c reset (as the repair, 1.6), L kept and marked. C uncheckable → no view
  change, C marked (item 7a). WARN with the reason; counter
  `n42_am50_unverified_at_restore_total{term}`. `RestartView` carries `unverified_lock` /
  `unverified_committed`; the node logs both.
- The mark (`unverified_at_restore`): the "already verified" shortcut of
  `verify_qc_any_domain_or_known` does not apply; `offer_held_certificates` skips it; the
  orchestrator's view-report / view-cert candidates drop it (the best entry certificate, L's own
  record, included); `may_propose` refuses (`ProposeRefusal::UnverifiedLock`, item 4). The own Timeout
  still carries L as high_qc (unchanged).
- Re-check (item 3a) before and after every `process_event` and at `on_timeout` (correction, section
  9: this was not "every event"; the main message path and five other engine entries skipped it
  until the second review): verified → mark
  cleared, INFO, `n42_am50_reverified_total`; superseded (the lock or C replaced by a certificate
  this node verified) → mark dropped; FAILED → ERROR, `n42_am50_restore_corruption_total`, the
  corruption is latched: every later event and the timer return `Err`, nothing is signed, and the
  orchestrator's run loop logs an ERROR and panics (a critical-task panic stops the node).
- Trigger in practice: entering L.view + 1 enters L's epoch, and the engine carries the current set
  forward by its live rule (`advance_to_epoch`, nothing staged). The set lookup is then known, and the
  first event re-checks L ("an epoch entered"). A C above the view stays marked until the node
  enters its epoch (re-checked at the end of that event). On native, a signature that fails under
  the now-known set with a fitting bitmap stays uncheckable (case 2) until the changes cache fills.
- C > V does not reach the engine from the node (the snapshot LOAD guard keeps C <= L <= V); 7a is
  covered on the engine.

### Tests (`am48_restart_tests`, `am48_pin_fixture`)

Case 1 (native, epoch length 30, QC(31) in the unstaged epoch 1, with lvv/lcvv 30/30, 31/30, 31/31) →
32, L kept and marked, entry journalled, c reset; case 2 (native commit-domain lock over changes) → 9;
the shared table under H2-v4 as written and on native (unverifiable lock row → L + 1 marked;
unverifiable C row → no move, C marked); not held / no proposal / own Timeout carries L; set known →
verified → mark cleared; set known → FAILED → stop (native: bitmap of another committee size; H2-v4
without fixed membership: another committee) with every event and the timer refused and nothing
signed; changes cache fills → verified, or a different cached hash → stop; uncheckable C does not set
the view, not held, still marked until its epoch; the event that enters C's epoch clears the mark;
fixed membership (Profile 1, H2-v4, epoch length 21): the lookup is known for views up to 10^6 and a
lock in a later epoch takes the verified repair; a malformed bitmap still refuses. Fixture 4 on native:
49 with QC(48) marked; under another genesis: refused.

Mutations (each caught): held shortcut kept for a marked QC; propose gate removed; re-check before
the event removed; re-check after the event removed; timer latch removed; L not setting the view; C
setting the view; changes cache ignored; lock not marked. Equivalent: the explicit latch check (a
FAILED mark stays set and fails again on the next event, before any processing).

### Mini-cell with the AM50 build (not the replay gate)

`/data/n42-build/matrix-n42-26/am48s3cell/run-20261209T220602Z/REPORT.txt` (NEW_BIN sha256
ae9b80af…d80d): term, kill, r2, ahead PASS with the extended checker. ahead: snapshot 48, lvv/lcvv 52,
tv 49, lock QC(52) → 53 (Certificate: Profile 1, the set is known, AM50 not taken;
`unverified_lock=None`), two proposals, no signature at or below 52.

## 9. Second review of #170 (n42-52, APPROVE WITH NOTES, 2026-12-09)

Review: `/data/n42-build/audit-notes/n42-26-pr170-second-review-n42-52-2026-12-09.md` (caca4bef..fa586be6;
no Profile-1 safety or start-refusal finding). Six items added on the branch; LOW-B and N1 are a
separate follow-up (AM50 1b, ruled after this PR: `AM50-1b-FINAL-case2-checkable.md`).

### Correction to section 8

Section 8 and the PR text said the mark is re-checked "before and after every event". It was not:
only `process_event` and `on_timeout` ran the re-check and the stop latch. `process_authenticated_message`
(the orchestrator's main message path), `announce_timeout`, `revisit_standing_proposal`,
`process_view_cert_tc` and the `adopt_*` entries skipped both; the stop waited for the run loop's
next check. Fixed by N2 below.

### Items

1. LOW-A, durable start refusal. In the FAILED branch of the re-check the engine writes a marker
   through the vote-log sink (`VoteLogWriter::record_restore_corruption`, default no-op) before it
   returns `Err`. `FileVoteLog` writes `am50_restore_corruption.txt` beside `vote_log.bin` (view,
   time, reason, how to clear), `sync_all` on the file, then the directory. `main.rs` checks it right
   after the vote-log path is known, before the journal is classified, the vote log opened and either
   engine constructor runs, so every start path refuses (`persistence::refuse_restore_corruption_marker`,
   operator message: repair the consensus state, then move the file out). A marker write that fails
   still stops the node and logs an ERROR saying the next start will not refuse. The file is in CP1
   init's `NODE_STATE_FILES`. The marker is written once (the latch returns before the check).
2. LOW-C. `range_sync.rs` (the first round's anchors: C strict, L loose) and the PeerConnected
   ancestry seed in `orchestrator/mod.rs` skip a QC marked unverified at restore. The other range
   readers (`:307`, `:592`), `h2_v4_known_committed`, `header_qc` and the startup head are unchanged
   (on the node only L is ever marked; the reviewer rates them wasted fetches at most).
3. N2. One helper, `with_restore_recheck`, runs the re-check before and after an entry; applied to
   `process_authenticated_message`, `on_timeout`, `announce_timeout`, `enter_live`,
   `enter_live_at_start`, `revisit_standing_proposal`, `process_view_cert_tc`, `adopt_verified_qc`,
   `enter_on_view_cert_qc`, `adopt_view_report_floor`, `adopt_view_report_qc` (`process_event` keeps
   its own two calls). At the signing gate: every consensus signature (Proposal, leader self-vote,
   Vote, CommitVote, leader commit self-vote, Timeout, NewView: the seven `signing_profile.sign` call
   sites) now goes through `sign_consensus_message`, which refuses once latched;
   `check_signing_profile` refuses once latched; `sign_view_report` returns `None`. So no entry point,
   listed or not, can sign after the latch.
4. Node-level guard (AM50 item 7 as code): `refuse_profile1_unverified_restart` refuses the start
   when `profile1_node` and `restart.unverified_lock` or `unverified_committed` is set; called once,
   right after the restart view.
5. SAVE guard (AM48 1.5b): `save_consensus_state` on a snapshot that fails `validate()` now logs
   ERROR, counts `n42_am48_snapshot_save_refused_total` and `debug_assert!`s (no panic in release),
   and still writes nothing. Test: a save with L 12 above V 11 leaves the earlier file (V 10, L 9)
   byte-identical, no temp file, counter 1; debug builds assert, release builds return `Err`
   (checked in both).
6. N3. `restore_view_entry` runs before the marking, so it held L. The restart view now sets the
   marks before its entry write and the view move, then `exclude_unverified_from_view_entry` drops a
   marked QC from the held best entry certificate and from `start_enter` (the start record and the
   other held certificates are offered again). `view_reports_backed` does not count a durable record
   that is a marked QC (`durable_cert` is kept beside `durable_enter`). A re-check that verifies the
   mark offers the held certificates again.

### Tests

`am48_restart_tests` (+4): the failed re-check writes the marker before stopping (once; a failed
marker write still stops); the main message path (an authenticated Timeout) re-checks and stops, then
every listed entry, `check_signing_profile`, `sign_consensus_message` and `sign_view_report` refuse,
nothing signed or sent; the main message path clears a verified mark; a marked lock is no entry
certificate and backs no view report (lvv 31 backed only by L) and is held again once verified.
`orchestrator/tests/am50_restore_marks` (2): range anchor and PeerConnected ancestry fetch, each
against an unmarked control. `persistence` (2): SAVE guard; marker refuses the start and clears. Node
binary (2): Profile-1 guard; the marker check precedes the vote-log open and both engine
constructors, the Profile-1 guard follows the restart view (source check).

Mutations, each caught: marker write removed; main-path re-check removed; range guard removed;
PeerConnected guard removed; N3 exclusion removed; N3 view-report check removed; a refused SAVE that
clears the lock and writes; the signing-gate latch removed; the `check_signing_profile` latch
removed.

Results (target `/data/n42-build/ci-targets/n42-26/am48s3f`, taskset 144-159): n42-consensus lib 542,
n42-consensus-service lib 576 plus integration, n42-node lib 381, n42-node bin 53, n42-init-snapshot
39, all ok; clippy `-D warnings` clean.

### Not in this PR

LOW-B and N1 (case 2 checkable: fill L's changes hash from a local durable record at restore) follow
after #170 merges, citing `AM50-1b-FINAL-case2-checkable.md` sha256
c905a263d95851a17bdfc1ad890b830474d6b70745aa08a2aaa4cb01900d625f. Until then the open issue in docs/01
(item 5) stands: a case-2-marked native node rejects every carrier of L, and more than f marked nodes
halt a native chain.

## 10. Delta 2 (HIGH-2) and AM50 1c: FAIL only on authoritative inputs

Review: "Delta 2: 68a23141" in `/data/n42-build/audit-notes/n42-26-pr170-review-e94cf39b.md`. Ruling:
AM50 1c FINAL, `/data/n42-build/audit-notes/rulings/AM50-1c-FINAL-authoritative-fail.md`, sha256
d97cc5d8fd9418bae8b75da33b19efe28d23f0428a46719044595c39440ee309 (n42-52, 2026-12-09; generalises
HIGH-2 and MEDIUM-3).

### Problem

- HIGH-2 (native): with a case-2 lock marked, a valid leader proposed L's own block with forged
  validator changes. `process_proposal` cached the forged changes hash, and the re-check treated the
  mismatch as corruption: latch, plus (since section 9) the durable marker. One Byzantine leader could
  brick an honest node.
- MEDIUM-3 (native, dynamic membership): case 1 "becomes known" rested on `carry_epoch_forward`, which
  assumes nothing changed. With a committed change missing from the restored state, a genuine lock
  over another committee size failed the bitmap check: a false FAIL and an honest marker.

### Rule (1c)

FAILED (start refused, latch, marker) only when every input is authoritative:

- (i) the set is known exactly: fixed membership, or staged, or derived from a committed change the
  node holds; not a set carried forward;
- (ii) a changes hash comes from a verified Decide, or is recomputed from the journalled block whose
  hash equals the certificate's, or was persisted with L;
- (iii) the certificate is the node's own durable record.

Any other mismatch is "cannot be checked": mark, no refusal, no marker, re-check when the
authoritative input arrives.

### Implementation

- `EpochManager::carried_epochs`: epochs whose set was carried forward. They are noted by
  `carry_epoch_forward` and by `advance_to_epoch` (without a staged set: every crossed epoch; with
  one: those after the first), and trimmed with history.
- `exact_validator_set_for_view`: the known set, unless the epoch is carried. Fixed membership,
  epochs disabled and a staged next set are exact.
- `settle_carried_epoch` (engine: `settle_carried_epoch_set`, re-check around it, refused on
  Profile 1) replaces a carried guess with the committed set of that epoch and the later carried
  epochs, and marks them exact.
- `decided_changes_hashes`: filled only in `decision.rs` after the Decide's CommitQC verified over
  its hash.
- `check_restored_qc`:
  - A bitmap misfit or a signature failure is FAILED only under an exact set.
  - On native, a decided hash completes the check: verified, or FAILED under an exact set.
  - A proposal hash verifies the QC when it matches; a mismatch is uncheckable.
- (ii)'s journalled-block recompute and the hash persisted with L are AM50 1b, the follow-up after
  #170. Until then only a verified Decide is authoritative for a changes hash.
- (iii) holds by construction: the restore checks only the restored lock and committed QC.
- Profile 1: unchanged. Fixed membership makes every set exact and H2-v4 has no case 2, so the
  restore outcome and the refusals are the same. The node-level guard (section 9, item 4) stays. No
  cell rerun.
- Open, for n42-52 with 1b: no production path calls `settle_carried_epoch_set` yet. A committed
  change for an epoch this node already carried arrives today through
  `apply_validator_changes_from_sync`, which stages the next epoch instead. Wiring the sync path to
  settle a carried epoch is native dynamic-membership work (MEDIUM-3's area). Until then such a lock
  stays marked rather than failing, which is the safe side of 1c.

### Tests

- Required by 1c:
  - A forged-changes proposal for L's block from a valid leader (the reviewer's probe): the forged
    hash reaches the cache; no latch, no marker, still marked.
  - A carried set with a genuine five-member lock: not failed, no marker, still marked; the
    committed set restored → verified, mark cleared.
  - Fixed membership with a wrong-width bitmap: still refused at start; re-checked → FAIL and marker.
- Also:
  - A decided hash mismatch → FAIL and marker; a proposal hash mismatch → still marked.
  - A verified Decide records its hash as decided.
  - H2-v4 with another committee: only marked under the carried set; FAIL and marker once the exact
    set is settled.
  - The marker and main-path tests now settle the epoch first (an authoritative FAIL).

### Mutations (each caught)

A proposal mismatch FAILS; the Decide hash not recorded; the exact lookup ignores carried epochs;
`advance_to_epoch` notes no carried epoch; a bitmap misfit FAILS under any set; the decided hash
ignored; settling does not mark the epoch exact.

Results (target `/data/n42-build/ci-targets/n42-26/am48s3g`, taskset 144-159): n42-consensus lib 544,
n42-consensus-service lib 576 plus integration, n42-node lib 381, n42-node bin 53, n42-init-snapshot
39, all ok.
