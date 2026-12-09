# devlog-279: swapped justify (P2P-OPEN row 3), 2026-12-09

Liveness fix on main, all profiles; not for the cutover pins.

## Problem

The proposer's signature covers (view, block[, changes]) and not the
justify (Profile 1 signs the H2-v4 message, h2_v4.rs; native signs
view || block || changes_hash). A relay that sends a copy of the honest
leader's Proposal(V) with the justify replaced by a valid stale QC (at or
above the lock) ahead of the genuine copy made the node keep that justify:
the genuine copy was a repeat, the extends rule refused (the block's parent
is the genuine justify block), and the node cast no Round-1 vote in V. By
test on pin 675a9448 this holds on Profile 1 (the native pin voted
optimistically on the first copy); on main both profiles were exposed
(#166 removed the native optimistic vote; R1 stayed bound to the first
justify, N6). Known issue in the manual; P2P-OPEN row 3.

## Ruling (n42-52, 2026-12-09, all three clients)

Keep per (view, block) up to 4 verified justifies, each of which passed the
full proposal rule on arrival (proposer and signature, justify verified
against its view's set, justify view below the view, rank against the
lock), preferring the highest justify view; cast Round 1 with the one the
block's parent matches; swap only before any Round-1 vote in the view;
extends, vote order (1.5a), floor and has-voted re-run at cast time; signed
and journalled vote bytes unchanged. Buffer: at most 4 copies per (view,
sender, block), evict the lowest justify view; drop a buffered Proposal
whose justify view is below the current lock. Reference: gov5's reviewed
version (`gov5-am48-step2-second-review-n42-52-2026-12-09.md`, "Delta
b7db249c..4ff16d32", findings D1/D2/Q1-Q5).

## Implementation

- `PendingProposal.other_justify_blocks: Vec<B256>` (#166, R2 ancestry only)
  becomes `alt_justifies: Vec<(B256, ViewNumber)>` (`MAX_ALT_JUSTIFIES` = 4).
  A repeated copy reaches it only after the whole of `process_proposal`
  (proposer, signature, equivocation commitment, justify verified, below the
  view, `is_safe_to_vote`). `note_alt_justify` drops duplicates and, when
  full, replaces the lowest-view entry only with a strictly higher one.
- `promote_matching_justify(block)` (proposal.rs): when the block's parent
  is known, no Round-1 vote was cast in the pending view
  (`last_voted_view < view`), the current justify is not the parent and is
  not genesis, it swaps in the highest-view alternative whose block is the
  parent (the old one goes back into the alternatives). It runs on all three
  Round-1 release paths, before `deferred_vote_is_safe` (N4, which therefore
  judges the justify the vote is cast with — gov5's D2 is closed by
  construction) and `extends_justify`; `send_vote` re-runs `may_vote_in`
  (1.5a, E7a, floor, has-voted). `round1_vote_justify_views` (AM38 item 6)
  records the swapped justify view. The vote signs (view, block) and the
  vote log keeps the view: no signed or journalled byte changes.
- R2 ancestry (`commit_vote_ancestry`) links through the current justify or
  any alternative, as before.
- Buffer: the three buffering sites go through `buffer_future_message`.
  After `refuse_failing_future_proposal` (now also verifying the justify QC
  when the proposal's set is checkable — copies are ranked by justify view,
  so a forged high justify must not rank), a Proposal whose justify is below
  the lock is dropped, buffered Proposals the lock has passed are pruned, a
  copy with the same justify (block, view) is not buffered twice, and copies
  of one (view, proposer, block) are capped at `MAX_FUTURE_PROPOSAL_COPIES`
  = 4, a new one replacing the lowest justify view only when strictly
  higher. The global cap (256, lowest message view evicted) is unchanged.

## Other unsigned fields (inventory, 2026-12-09)

Unsigned Proposal fields on n42-26: `justify_qc`, `prepare_qc`,
`tx_root_hash`, `validator_changes` (Profile 1 refuses non-empty changes;
native signs their hash). Only the justify could shut out the genuine copy
on the live path (the pending proposal keyed by (view, block) kept the
first copy's justify). `prepare_qc` is processed per copy (verified, then
adopted) and the equivocation tracker keys the signed bytes, so a copy
without it or with another is harmless live; `tx_root_hash` is written to
`pending_tx_roots` and never read. In the future buffer copies are deduped
by justify, so a copy sent first without the piggybacked QC would have
hidden the genuine one's: a later copy with the same justify whose
piggybacked QC verifies and is higher replaces the kept one's.

## Tests (state_machine.rs, `swapj_*`, Profile 1 and native each)

- `swapj_two_stale_alternatives_then_the_genuine_one_vote` (n42-52's
  "two stale alternatives, genuine last"; also checks the vote's signature
  equals a fresh signature over (5, block)).
- `swapj_the_highest_matching_justify_is_preferred`.
- `swapj_a_stale_justify_below_the_lock_is_refused`.
- `swapj_no_swap_after_the_round1_vote`.
- `swapj_thirty_two_stale_copies_then_the_genuine_one_live` and
  `..._buffered` (n42-52's "32 stale copies then the genuine one"; the
  buffered one also checks the cap, the below-lock drop and the prune).
- `swapj_a_future_copy_with_a_forged_justify_is_not_buffered`.
- `swapj_a_copy_without_the_piggybacked_qc_first_does_not_shut_out_the_genuine_one`
  (live: the genuine QC is adopted and R1 cast; buffered: the kept copy
  carries the genuine piggybacked QC).
- `vej_commit_vote_links_through_a_relayed_copys_justify` updated: R1 is now
  cast with the second copy's justify (the one the parent matches) instead
  of being withheld (the old N6 binding); the R2 half is unchanged.

Mutations (each caught): no swap (4 tests); lowest instead of highest
matching justify; no per-proposal cap; no below-lock drop; no prune; no
"no swap after R1" guard; no justify verification before buffering; no piggybacked-QC upgrade.
Equivalent mutant: replacing the lowest alternative also on an equal view
(a new copy must be at or above the lock, which is at or above every kept
alternative, so only equal-view QCs — an equivocating quorum — differ).

## Open

- A future proposal of another epoch under non-fixed membership is still
  buffered unverified (F5 of the #167 second review, P2P-OPEN rows 1 and
  5): its justify view ranks in the per-proposal cap unverified.

## Review fixes (independent review of d491d78d, fix first, no safety finding)

- L1 (forged piggybacked QC in a first buffered copy hid the genuine one's):
  a checked copy keeps its piggybacked QC only if it verifies
  (`piggybacked_qc_verifies`, the check `process_proposal` makes), and the
  duplicate upgrade also replaces a kept QC that does not verify (a kept
  copy may have been buffered unchecked). Test
  `swapj_a_forged_piggybacked_qc_first_does_not_hide_the_genuine_one`;
  removing both layers fails it (each layer alone suffices).
- L2 (lock genesis, a genesis-justify copy first, never R1): the
  `justify_block == ZERO` guard on the current justify is gone; the swap
  target is still the known non-zero parent, and N4 and the extends rule run
  on it. #168's rule (a genesis justify needs a known parent before R1) is in
  `extends_justify` and unchanged; its start tests still pass. Test
  `swapj_a_genesis_justify_copy_first_is_swapped_out`.
- L3 (introduced by d491d78d, F5 scope): a copy whose carrier could not be
  checked (another epoch under non-fixed membership, or an unknown set) is
  no longer deduplicated or ranked; it goes to the global cap as before
  this PR (the below-lock drop still applies). A checked copy whose
  duplicate was buffered unchecked replaces it when that one does not hold
  now. `refuse_failing_future_proposal` returns whether the copy was
  checked. Test (am48_adoption_tests)
  `unchecked_bad_signature_copy_first_does_not_shadow_the_genuine_one`.
- T1: `swapj_stale_copy_import_then_the_genuine_copy_votes` (realistic order:
  the genuine copy's own arrival path swaps and votes) and
  `swapj_rejoin_on_the_standing_proposal_swaps_and_votes` (AM42 rejoin);
  removing the swap from either path fails its test.
- Still open (F5): the per-proposal cap counts unchecked copies buffered
  earlier, before their epoch became current.

## Follow-up after n42-52's second review (2026-12-09)

Review: `/data/n42-build/audit-notes/n42-26-pr169-second-review-n42-52-2026-12-09.md`
(APPROVE WITH NOTES; #169 merged as main 3aed4e60).

### Tests (gaps the review found)

- m3 (drop the parent-match filter in `promote_matching_justify`) used to
  survive. `swapj_the_swap_target_matches_the_parent_not_only_the_highest`:
  primary QC(2) on X, genuine QC(3) on the parent P, relayed real QC(4) on Y,
  PrepareQC(5, B) before the import. The vote goes out with QC(3). Profile 1
  only: on native the PrepareQC casts CommitVote(5), and after that 1.5a
  forbids any Round-1 vote in view 5, so the scenario cannot be built there.
- m4 (skip verifying the justify on a live repeat copy):
  `swapj_a_forged_justify_on_a_live_repeat_copy_is_refused`.
- m1b (no N4 at cast time):
  `swapj_n4_refuses_a_swapped_justify_below_the_lock_at_cast_time`.
- The reviewer's other probes are kept as tests:
  `swapj_an_equivocating_leader_gets_one_block_voted`,
  `swapj_no_vote_after_a_timeout_in_the_view`, and
  `fixed_membership_boundary_copies_are_checked_before_buffering`
  (am48_adoption_tests). The last one now enters V + 1 with
  `advance_to_view`. The probe used a CommitQC(V), which raises the lock above
  the proposal's justify, so the replay refused the proposal by rank.

Mutation runs, each caught by the named test: m3, m4, m1b, and turning off
the dedupe below.

### Cost (P2P-OPEN row 2): byte-identical future copies

A copy that is byte-identical to a buffered future proposal is now dropped
before any verification. `buffers_identical_proposal` looks for the same view,
proposer and block, then compares the bincode encodings. It sits before the QC
jump, the carrier and justify checks, the kept-copy re-check (`kept_holds`)
and the piggyback check. Before this, a duplicate cost up to about 5 pairings.

The dedupe applies only to a proposal that is checked at ingress now, meaning
its set is known and it is in the current epoch or the membership is fixed.
A copy buffered unchecked while its set was unknown is not deduplicated. A
later copy, arriving after the set is staged, must still reach the QC jump.
`carrier_rule_unknown_set_does_not_move` failed on the first version, which
had no such condition. One edge remains: a copy buffered unchecked can become
checkable through an epoch change. An identical copy arriving after that is
dropped and does not jump early. The kept copy is still checked on replay.

A test-only thread-local counter (`VERIFICATIONS`) is incremented in
`check_proposal_carrier`, `verify_qc_any_domain_or_known` and
`piggybacked_qc_verifies`.
`swapj_a_byte_identical_buffered_copy_is_not_verified_again` asserts that a
duplicate leaves the counter at 0. Live repeat copies (the current view) still
take the full path; gossip dedup bounds them.

### Nits (recorded, not changed)

- `commit_vote_ancestry` (proposal.rs ~728) returns "linked" for a genesis
  justify even when alternatives are held. It does not look at the
  alternatives in that case. This is harmless, because the #168 rule already
  required a known parent for the genesis justify.
- `promote_matching_justify` (~1035) does nothing when the current justify
  already matches the parent, even if a higher alternative on the same parent
  is held. The vote then carries the lower QC on the same block. It is safe
  (same block, and N4 holds for the lower one), but it is not the
  highest-view preference.
