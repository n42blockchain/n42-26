# devlog-330: which certificates of a repeated proposal copy are checked (2026-12-29)

A proposal's signature covers the view and the block, not the justify, so copies of one proposal may carry different certificates. The justify of
each accepted copy is kept (`note_alt_justify`) and the vote is cast with the one whose block is the block's parent.

## Decision

A copy counts by the block and view of its justify. In a repeated copy of the pending proposal, `repeats_checked_qc` tells which certificate, justify
or piggybacked, is not verified again:

- one below the lock (a justify there is refused by the safety rule as before);
- one for a block and view whose justify was verified and is kept.

Always verified, repeated or not:

- a certificate that may be a commit this node has not looked at (`may_be_new_commit`): a commit counts by whatever message it comes;
- every certificate while the node abstains, because verified ones are then collected;
- everything in the first copy.

An unchecked certificate is stored nowhere. The lock is not below a kept justify, and only a higher view replaces it.

What changes in the answers: a copy with another aggregate under a kept block and view is a repeat (Ok, `ExecuteBlock` again) and not `InvalidQC`;
a justify below the lock is refused with `SafetyViolation` without a look at its signature, and its block is not named again.

Not taken: a limit on the number of checks per view (a genuine copy could then miss its check), and a memory of proposer signatures.

## Tests

- `swapj_variants_of_a_kept_or_stale_justify_are_not_verified_again` and `swapj_a_forged_aggregate_under_a_kept_justify_changes_nothing`: both fail
  without the change.
- `swapj_a_commit_under_a_kept_justify_is_looked_at`: fails when `may_be_new_commit` is left out of the rule.
- `swapj_every_arrival_order_gives_one_vote`, and `proposal_justify_copies` through the orchestrator, in one batch and in two: one vote, with the
  genuine justify.

## State

- [x] Change, tests of the two packages, clippy
- [ ] Second reading, full CI

As before: with no pending proposal every copy is verified, the proposer's signature is verified for each copy, and copies for a later view are
bounded in the number kept.
