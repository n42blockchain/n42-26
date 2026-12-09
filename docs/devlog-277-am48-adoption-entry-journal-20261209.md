# devlog-277: AM48 step 2, 1.2 / 1.3 adoption and entry journalling (2026-12-09)

Ruling: `AM48-FINAL-lock-below-view.md` (n42-52, 2026-12-09, sha256 13651b86…8e86), sections 1.2,
1.3, 4, 6 and 10. Step 2 of the section 10 order (1.5a was #165). Main only; not for the
cutover pins. 1.5b restore, B+ and V14-1 step N are later steps.

## 1. Design decisions

- **One adoption rule.** `adopt_qc_if_higher(qc, prepare_only, carrier)` is the 1.2 function for
  every QC carried by a message the engine does not otherwise process for its QC. With V the
  current view: `q < V`, or `q == V` on a carrier at or below V (`QcCarrier::AtOrBelowView`),
  raises the lock in place; `q == V` on a carrier above V or a reply 1.2 lists as moving the node
  (`QcCarrier::AboveView`) enters V + 1; `q > V` enters `q + 1`. Before, a QC above V was
  dropped on this path ("could not be snapshotted").
- **All entries go through the QC jump** (`jump_to_verified_qc`), which now takes the QC's
  domain as far as the path knows it (`QcDomain::Commit` for a Decide, a commit-QC pull and the
  CP1 anchor; `Unknown` otherwise).
- **Entry journalling at the entry (F8, section 4).** A QC jump and a TC entry journal their
  entry certificate (`journal_view_entry`) after the outputs are reserved and before the lock or
  the view moves. A failed write returns an error and changes nothing, not even the held best
  certificate. Before, a follower's entry was written lazily before its first signature in the
  new view, and a jump could leave a lock in memory that no durable entry backed. The extra
  write is not an extra fsync in practice: the first vote of the new view used to make the same
  write.
- **TC entry (1.3).** `T = max(VAT, high_qc.view + 1)` on a received TC (gossip NewView,
  `/rpc/view_cert/1`), an own TC and a future-collector TC. The TC is the entry certificate
  unless the HighQC enters strictly further; on a QC win c resets, on a tie the TC wins and c is
  kept (n42-26's strict `>`). VAT's leader still signs and sends NewView(VAT) when it enters
  T > VAT, after the entry of T is journalled.
- **Stale TC (F2).** VAT <= V moves no view; its HighQC is a 1.2 source (in place at or below V,
  `hqc + 1` above).
- **CommitVote before leaving (1.2 SHOULD).** Before a QC of V that is not known to be
  commit-domain moves a follower to V + 1, `commit_vote_before_leaving` runs the PrepareQC(V)
  path itself (`process_prepare_qc`, the held PrepareQC if any): it re-verifies in the prepare
  domain (a commit-domain QC fails and casts nothing), applies 1.5a, holds the vote when the block
  is not executed (Profile 1) or not durable (AM35), and writes lock and vote log before signing.
  Not for V's leader: its own vote would go into the commit collector the advance closes. A held
  vote is still dropped by the advance; keeping it is B+ (step 4).
- **view_cert and view report replies.** 1.2 lists both among the sources whose QC(V) enters
  V + 1. A prepare-domain QC(V) from a view_cert reply is processed as PrepareQC(V) (as before)
  and then enters V + 1 (`enter_on_view_cert_qc`); ruling 2 keeps the view_cert reply moving the
  node under B+. A view report reply's QC(V) enters V + 1 (before it stayed in V); one reply is
  one member's message, a single-sender carrier (ruling 2), which B+ (step 4) will hold. Only a
  report result at the V14-1 acceptance threshold is quorum-derived.
- **Piggybacked PrepareQC above V** enters `q + 1`, and the proposal of the view left is not voted
  on. Before, it was taken as a lock above the view.
- **Current-view Timeout with a HighQC above V** enters `q + 1` and the Timeout is not counted
  (it is for a view left). A failed entry falls back to counting it with the lock unchanged.

Alternatives not taken: a separate `adopt_qc_1_2` beside `adopt_qc_if_higher` (two functions for
one rule); journalling only on a QC win (F8 names every entry of T); casting the leader's own
CommitVote before leaving (no collector to receive it until B+).

## 2. Implementation

| File | Change |
|------|--------|
| `protocol/qc_adopt.rs` | `QcCarrier`, `QcDomain`; `adopt_verified_qc` jumps as commit domain; `enter_on_view_cert_qc` |
| `protocol/state_machine.rs` | `adopt_qc_if_higher` (1.2), `try_qc_view_jump` (in place below V, domain), `jump_to_verified_qc` (journal first, CommitVote first), `commit_vote_before_leaving` |
| `protocol/view_entry.rs` | `journal_view_entry` |
| `protocol/timeout.rs` | current/late/future/bad-signature Timeout HighQC; `tc_entry` / `TcEntry`; received, own and stale TC |
| `protocol/proposal.rs` | piggybacked PrepareQC above V; refused justify through `adopt_qc_if_higher` |
| `protocol/vote_floor.rs` | view report QC at V enters V + 1 |
| `consensus-service/orchestrator/view_cert.rs` | prepare-domain QC(V) reply enters V + 1 after its PrepareQC path |

Path table (n42-26 rows of AM48 section 2, `n42-26-lock-view-paths-2a8dd908.md`), after this change:

| Path | Before | After |
|------|--------|-------|
| 1b/1g Timeout, bad sender signature | `q <= V` in place, above dropped | 1.2 (future carrier: `q == V` enters V + 1) |
| 1a current Timeout | `q <= V` in place, above dropped | `q > V` enters `q + 1` |
| 1e/1f late Timeout, 3c late proposal, 4e late PrepareQC | `q <= V` in place | `q > V` enters `q + 1` |
| 1j future message QC | `q >= V` jump, below nothing | below V in place |
| 1c/1i/2a/2b TC entry | VAT, lock = HighQC (could be > V) | `max(VAT, hqc + 1)` |
| 2c stale TC | in place, unbounded (L > V possible) | in place up to V, else `hqc + 1` |
| 2e view report QC | `q > V` jump | `q >= V` jump |
| 3b piggybacked PrepareQC | lock, unbounded | in place up to V, else `q + 1`, no vote |
| 4f view_cert QC(V) | stays in V | V + 1 after the PrepareQC path |
| 6a/6b commit-QC pull, CP1 | `q >= V` jump | same, no CommitVote, entry journalled at the jump |
| 5b Decide, `decide.view > V` | lock, commit, locked_qc.bin, view `q + 1`, no entry | CommitQC journalled as the entry first; a failed write adopts nothing |
| 5b Decide(V) in V | commit, V + 1 | unchanged (L = V; entry written before the first signature in V + 1) |

Not changed here: 7a restart (`restart_entry_view`, 1.5b is step 3), the TC builder bound (1.4,
a SHOULD), 2d reported TC entry (`max(VAT, hqc + 1)` is V14-1 step N).

## 3. Tests

`protocol/am48_adoption_tests.rs` (21 tests after section 6, real BLS over four validators). Every row checks
`L.view <= V'` and, for a node that left V, a durable entry at or above the view reached.

- V-AM48 1.2 rows: late, current, current bad-signature, future, future bad-signature Timeout;
  piggybacked PrepareQC above and at V; refused justify (ruling A); view report QC; view_cert
  QC(V); commit-QC pull of V with no CommitVote.
- 1.3 rows: received TC with hqc below, at the tie and above VAT; the same under A22 rotation with
  tenure 8 (TC(10) -> VAT 16; hqc 14, 15 tie, 17 -> 18); NewView above VAT; own TC above VAT still
  sends NewView(VAT) with `entry:qc` journalled; stale TC with hqc == V and > V.
- F8: eight paths (a future Decide added in section 6) with a failing entry write stay in V with L not raised by the entry, no
  ViewChanged, nothing journalled; the same QC after the journal recovers enters.
- CommitVote first: a follower that voted in V receives Proposal(V + 1) justified by PrepareQC(V):
  CommitVote(V) goes out (vote log `commit:10` before `entry:qc:10`) before ViewChanged(V + 1).
- Shared vote-order table (rs main fa0ba9c98, `vote_order.json`, sha256 a1138061…761b): its eight
  commit rows run at the engine through Timeout(16) carrying PrepareQC(15), plus a control row;
  the RoundState half stays in `round::vote_watermark_table` (#165).
- Invariant across every adoption path: 14 paths (Decide added in section 6) × q in {7, 9, 10, 11, 13}.

Updated for the new write order: `qc_adopt` and `qc_jump_epochs_tests` (entry at the jump; TC
entry journalled for every member), `n7_a_qc_above_the_view_enters_its_successor_on_the_late_path`,
the V14-1 unbacked member (backed by the jump itself) and `view_entry_journal` (the JC is among
node 3's writes; the TC its buffered Timeouts complete is journalled in the same delivery).

Mutation checks (each reverted after): no entry write (14 tests fail), TC ignores its HighQC (6),
tie goes to the QC (2), QC above V dropped (4), no CommitVote first (3), piggyback locks above V
(2), journal error ignored (1), stale TC in place above V (2), current Timeout drops `q > V` (3).
Surviving: removing the commit-domain check before the CommitVote; equivalent, since a
commit-domain QC fails the prepare-domain check in `process_prepare_qc` and casts nothing.

## 4. Status

- [x] 1.2 adoption on every path above; 1.3 TC entry and stale TC
- [x] Entry journalling before the lock or view moves (F8, section 4)
- [x] CommitVote(V) before leaving on a prepare-domain QC(V) (SHOULD)
- [x] V-AM48 rows, shared-table commit rows, invariant test, mutation checks
- [ ] Late CommitVotes(V) after leaving V (SHOULD; with B+, step 4)

## 5. Next

Step 3, 1.5b restore: `restart_entry_view` (main.rs) takes max(V, L+1, C+1 after
re-verification, entry, lvv, lcvv, tv), AM46a restart arm, c kept on a watermark or entry-record
view. Then B+ (hold on single-sender carriers while a CommitVote(V) is pending or V's commit
collector is open; late CommitVotes(V)), then V14-1 step N.

## 6. Review follow-ups (PR #167, review f0afe0c0)

Review: `audit-notes/n42-26-pr167-review-f0afe0c0.md` (independent, FIX FIRST).

- **M-1 fixed.** `process_decide` with `decide.view > V` raised the lock, committed, fsynced
  locked_qc.bin (`advance_durable_lock_on_commit`) and entered `q + 1` without an entry record: a
  crash before the snapshot restarted with locked_qc.bin above the snapshot view. Decide is exempt
  from the future buffer and never reached the QC jump, and neither the path table nor the
  invariant test listed it. Now its CommitQC is journalled as the entry after the output
  reservations and before staging, lock, commit and durable lock; a failed write returns the
  error with nothing changed. Decide(V) in V is unchanged (no new fsync on the commit path).
  Tests: `decide_entry`, a "future Decide" F8 row, Decide in the invariant test (now 14 paths);
  the test's entry check exempts only the normal Decide(V). Mutant "no journal on a future
  Decide" is killed by 3 tests.
- **L-1 fixed (wording only).** A single view report reply is a single-sender carrier, not a
  quorum statement; code comments and section 1 say so. Behaviour unchanged in this step.
- **L-4 fixed.** `note_verified_tc` now runs after the entry write on the received-TC and
  formed-TC paths, so a failed write leaves the held TC as it was too.
- **L-5 fixed.** The CP1 anchor retry comment in `range_sync.rs` names the failed entry write.
- **L-2 (V14-1 step N, no code).** A reported TC(V) with HighQC V reaches
  `adopt_view_report_qc(tc.high_qc)` and now enters V + 1 as a QC entry (c reset), where 1.3
  would enter by the TC (VAT, c kept on the tie). Lower bound only (V + 1 <= VAT), timer only. The
  reported TC's own entry rule `max(VAT, hqc + 1)` is V14-1 step N.
- **L-3 (pre-existing, note only).** A future Proposal's piggybacked PrepareQC is not a jump
  source (`extract_qc_from_message` returns the justify only); it is adopted at replay.

## 7. Carrier rule (n42-52, after rs's second review of its step 2)

n42-52 asked all three clients whether a real PrepareQC(V) inside a carrier
whose own signature is invalid moves the node from V to V + 1, and ruled
that step 2 must not: on `q == V` the node moves only after the carrier's
own signature verifies, and a PrepareQC must have `qc.view == view`;
otherwise the QC is taken in place. A verified QC above V still jumps,
whatever carried it. This is P2P-OPEN row 1 ("nothing is taken from a
carrier that is itself rejected"). Liveness only; the cutover pins are
unchanged (the fleet firewall covers them).

Probe (throwaway tests, follower in V = 10, lock 5, Native and Profile 1
H2-v4 alike):

| carrier with QC(V) | pin 675a9448 | main 70da40d5 | step 2 f0afe0c0..5f3d418c | this commit |
|---|---|---|---|---|
| (a) Proposal(V+1), garbage proposer signature | moves to V+1 | moves | moves | in place |
| (b) Timeout beyond the window, bad signature | moves | moves | moves | in place |
| Timeout inside the window, bad signature | in place | in place | moves (N7 branch, `AboveView`) | in place |
| Timeout(V), bad signature | in place | in place | in place | in place |
| (c) PrepareQC{view V+1, qc QC(V)} | moves | moves | moves | in place |

On the pin and main the move is `try_qc_view_jump` → `jump_to_verified_qc`
(`qc.view + 1 > V`), reached from the future-message branch of
`process_message_inner` before the carrier is checked; the carrier's
signature only fails afterwards in `process_proposal` (or never, for the
far Timeout and the PrepareQC).

Changes:

- `try_qc_view_jump` takes the vote proof and, for `qc.view == V`, asks
  `carrier_holds`: a Proposal needs the view's leader as proposer and its
  signature under the exactly known set of its view; a Timeout its
  sender's signature under that set; a PrepareQC a QC of its own view and
  block (kept explicit as defence in depth, review M7, although a future
  PrepareQC with QC(V) can never satisfy it); a Decide holds. Otherwise the
  QC raises the lock in place and the message is buffered or dropped as
  before.
- `adopt_qc_if_higher` loses its carrier parameter: every caller is a
  carrier the node does not otherwise process (late, stale, refused, bad
  signature), so a QC of V is always taken in place there and only a QC
  above V jumps. The N7 branch of `collect_future_timeout` therefore no
  longer moves on QC(V). `QcCarrier` is removed.
- `adopt_verified_qc` (`commit_qc/1` answers, the CP1 anchor; no signature
  of their own): a prepare-domain QC of V is taken in place, a CommitQC(V)
  still moves the node.
- The view report reply (`adopt_view_report_qc`) still moves on QC(V): its
  reporter's signature over the round nonce is checked in `check_report`
  before the engine sees the QC. The view_cert reply moves by ruling 2.
- P2P-OPEN row 2: a future Proposal whose set is known and whose proposer
  or signature fails was buffered with no error and refused only on
  replay; it could also evict an honest buffered message. It is now
  refused at ingress with the error `process_proposal` would return
  (`refuse_failing_future_proposal`, the same checks via
  `check_proposal_carrier`), before it takes a buffer slot. A proposal
  whose set is not known exactly is buffered as before. Cost: one BLS
  verification per buffered future proposal, which replay paid anyway.
- An honest Proposal or Timeout for a view whose set is not known exactly
  (an unstaged epoch boundary) does not move the node on QC(V): it is
  taken in place until the set is staged or another carrier arrives
  (`carrier_rule_unknown_set_does_not_move`).

Tests: `future_timeout_bad_signature_qc_of_view` now expects in place for
QC(V) (and q + 1 above V); new `carrier_rule_future_proposal`,
`carrier_rule_timeout_beyond_window`, `carrier_rule_mismatched_prepare_qc`,
`carrier_rule_fetched_qc_of_view`, `carrier_rule_unknown_set_does_not_move`,
`future_proposal_failing_carrier_is_not_buffered`. Mutations, each caught:
no carrier check (3 tests), Proposal arm always true, Timeout arm always
true, PrepareQC arm always true, fetched prepare-domain QC(V) jumps, no
ingress refusal, set guessed instead of known.

## 8. Merge with #166 (main d47a746d)

The integration of step 2 on main with #166 (native vote extends-justify)
failed five tests; none was a defect. Every R2 path, including the
CommitVote cast before leaving V, goes through `process_prepare_qc` and so
through #166's ancestry check.

- Four `vej_` tests deliver the leader's Proposal(2, justify PrepareQC(1))
  to a node in view 1. Step 2 moves the node to view 2 on that valid
  carrier and first casts CommitVote(1) on the justify block (AM48 1.2; no
  proposal of view 1 is held, so the ancestry check does not judge it, and
  the test engine has no AM35 store to hold it). Their counters saw that
  extra vote. The tests now drain the delivery and assert that its only
  vote is exactly CommitVote(1) on the justify block
  (`vej_left_view_1_with_commit_vote_on`); every assertion on the view-2
  block under test is unchanged.
- `commit_vote_before_leaving_on_a_higher_proposal`: after #166 a
  parentless `BlockImported` no longer releases the native Round-1 vote,
  so the CommitVote(V) became the first signature in V and wrote the
  entry record before itself (the write order of v1.4). The test now
  imports with the parent, restoring its premise that the follower voted
  in V, and asserts that vote.
- In production a CommitVote for a block this node never received is held
  by the AM35 durability step (`ensure_block_durable` returns Unavailable).

## 9. Second review (n42-52, APPROVE WITH NOTES)

Review: `/data/n42-build/audit-notes/n42-26-am48-step2-second-review-n42-52-2026-12-09.md`.

- **F1 (= D2-1), fixed.** The ingress refusal checked a future Proposal of
  epoch E + 1 against the next set staged now, but a later changes-carrying
  Decide in E re-stages it (`commit_pending_changes`). A lagging node then
  dropped an honest leader's Proposal it used to buffer and check on
  replay (native only; no peer penalty, its Round-1 vote was lost). The
  refusal now applies only when the proposal's view is in the current
  epoch or the membership is fixed; anything else is buffered as before.
  Test `next_epoch_proposal_is_buffered_not_refused_at_ingress` (stale set
  staged, then re-staged, CommitQC entry, replay accepts the proposal);
  the current-epoch refusal stays covered by
  `future_proposal_failing_carrier_is_not_buffered`. Mutation (no epoch
  condition) caught.
- **M4 gap, closed.** `forged_qc_above_view_is_not_adopted` feeds a QC
  above V signed by a foreign set to `adopt_qc_if_higher` (either domain
  check): neither adopted nor jumped. The skip-verification mutation is
  now caught by this file.
- **F4, comment only.** The future-Decide entry write may precede a
  failing `commit_pending_changes`; the record then says `decide.view + 1`
  while the node stays in its view. Harmless (an entry record is a lower
  bound); noted at the write in `decision.rs`.
- **SHOULD row, native AM35, tested.**
  `no_commit_vote_before_leaving_when_the_block_is_not_durable`: the block
  of V is not durable here (`ensure_block_durable` reports it missing), so
  no CommitVote(V) and no R2 record; the node still enters V + 1. Mutation
  (durability ignored) caught.
- **SHOULD row, Profile 1, recorded.** An unexecuted block's CommitVote(V)
  is held by the own-execution rule and dropped by the advance to V + 1
  (`advance_to_view` clears the held PrepareQC). Not tested here: the AM48
  test node is native; the existing Profile 1 hold tests cover the hold,
  the drop-on-advance row is left for the B+ step (4), which changes it.
- **F2, open (nit).** The q <= V / q > V rule is coded at eight sites
  (`adopt_qc_if_higher`, `try_qc_view_jump`, `process_timeout`,
  `adopt_stale_tc_qc`, the piggybacked PrepareQC, `adopt_verified_qc`,
  `adopt_view_report_qc`, `process_decide`), sharing only
  `jump_to_verified_qc`. All apply the rule as written; the risk is drift.
  Fold them into one function in a later step.
- **F3.** One member's validly signed Timeout(V + k, PrepareQC(V)) or view
  report reply moves every honest node to V + 1. Allowed by the ruling
  until B+ (step 4).
- **F5, open, pre-existing (P2P-OPEN rows 1 and 5).**
  `enter_view_by_received_tc` (timeout.rs, ~653) and `process_new_view`
  (~584) use `validator_set_for_view`, which falls back to the current set
  for an unknown epoch on non-fixed membership, not the exact set; AM48
  now lets such a TC's HighQC raise the entry view. Future Timeouts and
  Proposals whose set is not known are still buffered unverified and can
  evict honest lower-view entries from the bounded buffer.
- **D2-2, accepted (as for rs).** On a non-fixed chain with no next set
  scheduled, the first Proposal(V + 1, QC(V)) of a new epoch does not move
  a node in V (its set is not known exactly, so the carrier is not checked
  and QC(V) is taken in place); the node moves on its own timeout or
  another carrier. Liveness only.
