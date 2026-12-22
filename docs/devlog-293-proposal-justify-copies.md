# devlog-293: copies of one proposal with other justifies (2026-12-22)

## Question

Ruling 36, item 1. The proposer signs the view and the block hash, not the justify. A relay can send the proposal with an older genuine QC first.
Can that cost this node its Round-1 vote?

## Answer

No, not on main since devlog-279 (#169). The pins keep the first justify and stay exposed.

- `process_proposal` keeps the justify of every copy that passed the full rule (`note_alt_justify`).
- `promote_matching_justify` takes the one whose block is the block's parent, before the own Round-1 vote only. The import, the check, the second
  copy's arrival and the rejoin all use it.
- A copy for a future view: at most 4 copies per view, proposer and block, ranked by justify view.
- In front of the engine nothing drops the second copy. The gossip message id covers all bytes, the AM36 verdict looks at view ranges only, and the
  orchestrator holds back only repeated Timeouts.

One part of the rule was not met: the number of QC checks in the engine. One block and view have a genuine QC per signer subset, and `tx_root_hash` (unsigned) makes the
bytes of any copy new. Each such copy of the current view's proposal was verified in full. In the new test 40 variants of one justify cost 80 checks,
without counting the piggybacked QC.

## Decision

A copy counts by the block and view of its justify. So, inside the engine, for a repeated copy of the pending proposal:

- the same signed message under the same signature is not verified again (this also holds without a pending proposal, once a copy was verified in
  the view);
- a justify below the lock is refused before it is verified (the safety rule refuses it anyway). Its block is then no longer bound to its view, which
  a verified one still was;
- a justify whose block and view are already kept is not verified again, and it never becomes the lock: only a QC verified here does;
- a piggybacked QC at or below the lock is skipped; it would not move the lock.

Seen from outside, one answer changes: a copy with a forged aggregate under a kept block and view was refused with `InvalidQC`; it now returns Ok
and emits `ExecuteBlock` again, like any repeated copy. The forged QC is stored nowhere.

As before: the first copy, another block hash for the view (equivocation), the vote and its durable record, the wire.

Rejected: a limit on the number of checks per view. Forged copies would use it up and shut out the genuine one, which is the attack itself.

## Bound

- Places: the justify of the first copy plus at most 4 others (`MAX_ALT_JUSTIFIES`), so 5 in all, one more than the ruling's 4. Kept as reviewed in #169.
- The genuine justify cannot be pushed out. A full list gives up its lowest view, and only for a higher one. A justify above the genuine one raises the
  lock above it, and then the safety rule refuses the genuine copy with or without this list. Two genuine QCs of one view on different blocks need
  more than f faulty members.
- Checks of genuine QCs in the engine, for the current view while its proposal is pending: a repeated copy's justify is verified only if it is new and
  not below the lock, its piggybacked QC only if it is above the lock. A verified one then raises the lock or is the one QC of the lock's own view.
  So their number is at most about the number of views between the lock and the proposal, whatever the signer subsets and the order. The exceptions are
  under "Open". The bound does not cover the proposer signature checked in front of the engine.

## Tests

All on Profile 1 and native, unless noted.

- `swapj_every_arrival_order_gives_one_vote`: the six orders of stale copy, genuine copy and import; one vote each.
- `swapj_five_rising_stale_justifies_then_the_genuine_one_vote`.
- `swapj_a_matching_justify_the_safety_rule_refuses_gives_no_vote`.
- `swapj_variants_of_a_kept_or_stale_justify_are_not_verified_again`: the only one that failed before this change.
- `swapj_a_repeated_copy_with_a_bad_signature_is_refused`.
- `swapj_a_forged_aggregate_under_a_kept_justify_changes_nothing`: lock and kept justify stay the genuine ones, one vote.
- `orchestrator/tests/proposal_justify_copies.rs`: both copies as network events, in one batch and in two.
- `copies_of_a_proposal_with_another_justify_are_not_duplicates` (n42-network): different message ids, both in range.

## State

- [x] Tests, fix, unit tests of the three crates, clippy
- [x] Independent review of the first commit: no safety or vote fault, two gaps in the bound (first two items below)
- [ ] Full CI

Open:

- No pending proposal. Every copy's justify is verified, genuine variants below the lock too: with the lock at QC(4) in view 5, 40 copies with a
  genuine QC(3) cost 41 checks. It is so when each copy so far was refused for its justify, after the view was given up, and on the leader, which
  holds no pending proposal for its own block. Not closed: the node fetches and binds the block of a verified justify even when the proposal is
  refused. A memory of the checked ones would have to be bounded, and then old QCs either cycle through it or shut out the binding of a genuine one.
- The proposer signature in front of the engine. The orchestrator's `authenticated_signer` verifies it for every copy (to bind the peer to its
  validator), so N copies that differ in `tx_root_hash` cost N checks there.
- A piggybacked QC above the view whose jump fails is not adopted, so it is verified again for each copy.
- Forged copies. A justify at or above the lock with a bad signature costs one check per copy, like any forged consensus message. Only the network's
  own limits bound it. A limit needs the engine's verdict to reach the peer score.
- Copies for a future view are bounded in number kept, but each non-identical one is still verified (a small constant per copy).
