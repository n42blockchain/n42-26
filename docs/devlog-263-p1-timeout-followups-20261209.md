# devlog-263: Profile 1 Timeout follow-ups (own Timeout counted on a retry; test gaps)

Date: 2026-12-09. Base: main 5638e8a8. Liveness and tests only; no vote, lock, floor or signing rule changes.
Source: `/data/n42-build/audit-notes/n42-26-next-pin-issues.md` items 11 and 12, the two open nits of the #150
review, and nit N3 of the last #153 review.

## 1. A Timeout first signed by the repeat path is now counted (item 11)

**Problem.** A member counts its own Timeout in its own collector only in `give_up_view`, which runs at the view's
first signing (timer expiry, f+1 join, AM42 announce). When that first signing fails at the journal write
(`record_timeout`), the phase is already `TimedOut`, so the next expiry takes the repeat path of `on_timeout`.
The repeat path journals, signs and broadcasts, but did not count the message. The member then needed 2f + 1
Timeouts from others, or a peer's TC or NewView, although its own signed Timeout was on the wire. If it was the
next leader it could not form the TC from exactly 2f + 1 Timeouts that included its own.
Found in the second #153 review (finding L3); pre-existing, and reachable after any failure of the first signing:
the journal write, or a broadcast the output channel could not take (the watermark is written, nothing is counted,
the phase is `TimedOut`). The fix covers both.

**Scope.** The repeat branch is not gated on Profile 1: the fix applies on every signing line (native H2 and the
gov5 profile too), where `give_up_view` already counts the own Timeout. The title and the index line say
"Profile 1" because the item came from the Profile 1 list; the new tests of this PR run Profile 1 engines.
(Corrected after the independent review of da3d0d16,
`/data/n42-build/audit-notes/n42-26-pr154-review-da3d0d16.md`, findings L2 and N1; devlog-266 adds a test on a
non-Profile-1 engine.)

**Fix** (`crates/n42-consensus/src/protocol/timeout.rs`, repeat path of `on_timeout`). After the repeat signs, the
engine checks whether the current view's collector already holds its own index (`TimeoutCollector::holds`). If not,
it hands the freshly signed Timeout to `process_timeout`, the same call `give_up_view` makes. That call counts it
and forms the TC when the quorum is reached. It cannot recurse into a join: the phase is `TimedOut`, so
`may_join_timeouts` is false. If the collector already holds the own Timeout, nothing is counted again and the old
quorum check runs as before.

**Why not always call `process_timeout`.** It would verify the node's own BLS signature on every repeat (every
base timeout while a view has no TC) only to hit the duplicate branch. The `holds` check keeps the common path as
it was.

**Safety.** The Timeout counted is one this node journalled (E7a) and signed in this call. Counting it writes only
the collector. A TC it completes is formed by the same code and the same quorum as before.

## 2. Tests

All in `crates/n42-consensus/src/protocol/state_machine.rs`.

- `timeout_first_signed_by_a_repeat_counts_toward_the_tc` (new), n = 7, quorum 5:
  - the timer expiry's write fails, the retry signs: the own Timeout is held, the count is 1; a further repeat
    re-sends and the count stays 1; three Timeouts from others leave the view alone; the fourth (2f) forms the TC;
  - four Timeouts from others arrive first and the f+1 join's write fails: the retry's own Timeout is the fifth and
    the TC forms inside the repeat.
- `profile1_timeout_repeat_rearms_the_deadline` (new): after a real 150 ms wait the repeat moves the deadline
  (`remaining()` grows by more than 75 ms). No test noticed a repeat path that did not re-arm (item 12: a mutation
  that removed the re-arm passed the whole lib suite); the armed fields alone do not show it.
- The three failing-journal tests of #153 now start from c = 3 (`am46_failing_log_engine_backed_off`: three views
  ended by TCs, n = 7, g = 3). The entry arm is `anchor + 12 s`, and after the counted failure `timeout(c)` is
  12 s, so the asserted 6 s arm is the base and cannot be `timeout(c)`. Before, c was 1 and `timeout(1)` equalled
  the base. The shared helper also checks that the retry moves the deadline, with the same 150 ms wait.
- `am46_entry_anchor_reads_the_high_qc_blocks_header` (new; #150 review finding 4): the header lookup answers a
  different time per hash, and for any other hash a time that moves the anchor to the `entry + I` cap. Two
  consecutive Decides check that the lookup is asked for the block the highQC certifies and that the armed delay
  is the one for that block's time. Before, every engine test used one time for all hashes.

The timing tests sleep 150 ms at a time: one sleep in each of the two failing-journal join tests (the expiry test
has none) and two in the repeat test, 600 ms in all (count corrected after the same review, N2). The
workspace's tokio has no `test-util`, so the clock cannot be paused; the margins (75 ms of 150 ms) tolerate a
loaded machine.

## 3. Small fixes

- `ConsensusEngine::view_entry` has its doc comment again; the AM46 field had been inserted between the comment and
  the field (#150 review nit 5).
- devlog-259 section 7: "An entry that signs nothing keeps the anchored arm" was imprecise. A join whose Timeout
  write fails signs nothing and has the base arm (section 8 there). The sentence now names the case it meant: an
  f+1 entry that does not join.

## 4. Not done: AM42 "not ready" answer (item 7)

Item 7 proposed that a validator not yet ready for consensus messages answer result 2 on
`/rpc/consensus_msg/1/ssz_snappy`, so the sender does not back off. The AM42 text (n42-rs
`docs/MIXED_PRODUCTION_STANDARD.md` at b53e764a4) defines the result byte as: 0 taken or ignored, 1 invalid,
2 rate-limited (excess requests, or no free signature-check slot). It gives no meaning for "not ready", and vector
V13 fixes when 2 is returned. Using 2 for a new condition is a protocol change for the coordinator to rule on, so
nothing was changed here.

## 5. Status and follow-ups

- Done: items 11 and 12, #150 nits 4 and 5, the devlog-259 sentence.
- Open: item 7 (needs a ruling on the AM42 result byte); the other items of the next-pin list are handled elsewhere.
  Ruled on 2026-12-09 and implemented in devlog-266, which also closes the review's L1, N3 and N5.
- Verification: see the PR for the local CI counts.
