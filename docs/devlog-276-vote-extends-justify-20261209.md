# devlog-276: every Round-1 vote checks the extends rule (2026-12-09)

Safety fix on `main` (607328c0), ruled by n42-52 on 2026-12-09. Evidence:
`/data/n42-build/audit-notes/n42-26-optimistic-vote-extends-justify-20261209.md`.

## Problem

The native signing profile voted Round 1 on the proposal alone ("optimistic
voting"). The proposal's signature covers (view, block, changes), not the
block's parent, so the vote never checked that the block's header parent is
the justify QC's block (HotStuff-2 Lemma 4.1). Two audit cases signed a vote:

- (a) the header's parent is an unrelated block;
- (b) the justify QC certifies another block of the parent's view.

Profile 1 (chain 94, testnet 1144) was not affected: it already votes only
after `BlockImportedWithParent` and abstains on an unknown parent (AM19). The
replacement pin therefore does not change.

## Design

1. No Round-1 vote on any profile before `header.parent_hash ==
   justify.block_hash` is checked (a genesis justify is exempt).
   `process_proposal` always records the pending proposal and votes only if
   vote evidence is present and `extends_justify` passes; otherwise the
   import releases the vote later in the same view
   (`release_import_gated_vote`). An unknown parent abstains on every
   profile. No sealed-header-in-Proposal variant (ruled out).
2. The orchestrator reports `BlockImportedWithParent` from the eager import
   (`finish_eager_import_completion`) on every profile, not only H2. The
   native cached-data path still sends `BlockImported(hash)`: evidence
   without a parent, which no longer releases a vote by itself.
3. Import evidence (block + parent) now survives view changes and timeouts
   on every profile (it used to be cleared on native). Without that, an
   import that completed before the proposal entering its view was lost and
   reth never reports it again: a liveness hole the old optimistic vote hid.
   It stays bounded by the existing FIFO; parents leave with their evidence.
4. Defence in depth, R2: `process_prepare_qc` asks `commit_vote_ancestry`
   before signing a CommitVote, on every profile:
   - a Round-1 vote in this view for the block: linked;
   - no proposal for the block held here (TC entry, catch-up, restart, a
     missed proposal): not judged, the CommitVote leaves (no honest R2 is
     refused; considered and dropped: judging against verified QC bindings,
     which the orchestrator drains after every message, so the answer would
     depend on timing);
   - a held proposal with a genesis justify: linked;
   - a held proposal, parent unknown: the PrepareQC is held
     (`held_prepare_qc`); the import re-drives it;
   - a held proposal, parent known and not its justify block: refused.
5. `N42_COLOCATED_VOTE=1`: the cached-data `BlockImported` it sends is now
   evidence without a parent, so it cannot release a vote before the import.
   The vacuous vote is closed; the knob only marks evidence early. Profile 1
   still refuses the variable at start.
6. `VoteRules::unknown_parent_abstains` is removed (every profile abstains).

## Cost

A native follower's Round-1 vote now waits for its own new_payload result
(previously it left with the proposal). This is the ~300-500 ms the old
comment described, the price of the rule.

## Tests

- Permanent: `audit_optvote_a_parent_not_justify_block`,
  `audit_optvote_b_justify_certifies_other_block_same_view` (native, both
  arrival orders, no vote; controls vote), `audit_optvote_p1_control`
  (Profile 1: no vote in (a)/(b); control votes only after the import, which
  arrives after the proposal in the same view: Q2).
- R2: `vej_commit_vote_refused_when_the_parent_is_not_the_justify_block`,
  `vej_commit_vote_held_until_the_parent_is_known`,
  `vej_commit_vote_without_a_proposal_is_not_refused`.
- Harnesses (integration, chaos 7-node, cold-start, bench) and unit tests
  now deliver the import with the justify block as parent, as reth does.
  `test_21v_deferred_voting_behavior` now asserts no vote on the proposal
  alone and one vote on the import.
- `vej_parentless_evidence_releases_no_vote`: block data alone (native cached
  data, `N42_COLOCATED_VOTE`) gives no vote; the import with the parent does.
- Mutations (each applied alone; n42-consensus lib, 450 tests):
  - M1 unknown parent passes the extends rule: `vej_parentless_evidence_releases_no_vote`;
  - M2 parent != justify passes: audit (a), (b), P1 control, two H2 tests, R2 refusal (6);
  - M3 R2 signs a block that does not link: `vej_commit_vote_refused_when_the_parent_is_not_the_justify_block`;
  - M4 R2 signs with the parent unknown: `vej_commit_vote_held_until_the_parent_is_known`;
  - M5 R2 held without a proposal (honest R2 refused): 6 tests incl. `vej_commit_vote_without_a_proposal_is_not_refused`;
  - M6 native clears import evidence on a view change: audit (a) (import-first control);
  - M7 the native optimistic vote restored: audit (a), (b), parentless, both R2 tests (5).

## Status

Done: engine, orchestrator, tests, docs. Next: independent review, local CI,
n42-52 approval.

## Review round 1 (independent review of 50b16653)

Findings and what changed:

1. **R2 hold could last the whole view** (medium). A follower eager import that
   returns Syncing/Accepted or an EL error is never resubmitted, so the
   parent never arrives; design item 4's "parent unknown: hold" then held an
   R2 a quorum had certified, and a restart before the data was journalled
   did the same. Changed: a parent not known here is **not judged**; the
   CommitVote leaves. The R1 side of that gap stays (abstaining is safe; a
   lost R1 costs this node's vote, not the view, unless more than f hit it).
   Considered and not done here: re-driving the follower eager import once
   its parent turns Valid (a separate liveness change in the import path).
2. **N6 first-justify binding also refused R2** (medium-low). The proposer's
   signature does not cover the justify; a relayed copy with another verified
   justify could bind the pending proposal and turn an honest R2 into a
   refusal. Changed: `PendingProposal::other_justify_blocks` keeps the justify
   blocks of later copies (at most 4); the R2 check links through any of
   them. R1 stays bound to the first justify (N6, unchanged; abstaining is
   safe).
3. **Forged envelopes could crowd real evidence out** (low-medium). The
   native cached-data `BlockImported(hash)` came from an unauthenticated
   envelope field and, with evidence now kept across views, shared the
   64-entry FIFO with real imports. Changed: native no longer sends it
   (`handle_block_data`, `ExecuteBlock` with data). It had become redundant:
   `BlockImportedWithParent` records the evidence itself. Only
   `N42_COLOCATED_VOTE=1` still sends it, and it releases nothing.
4. **Rejoin gave up a view it could still vote in** (low). Changed:
   `try_vote_standing_proposal` answers `AwaitingProposal` while the
   standing proposal's parent is not known (non-genesis justify).
5. **Test gaps**. Added `native_vote_extends_justify` (orchestrator, native:
   `handle_eager_import_done` with the justify parent votes, another parent
   does not), `vej_commit_vote_with_the_parent_unknown_is_not_held`
   (replaces the held test), `vej_commit_vote_links_through_a_relayed_copys_justify`,
   `vej_rejoin_waits_for_the_parent_instead_of_timing_out`.

R2 check now: R1 cast in the view, or no proposal held, or a genesis
justify, or the parent not known → sign; the parent known and none of the
copies' justify blocks → refuse.

Mutations (each alone; all caught):
- M1 unknown parent passes R1: parentless, rejoin;
- M2 parent != justify passes: audit (a), (b), P1 control, two H2 tests, R2 refusal;
- M3 R2 signs a non-linking block: `vej_commit_vote_refused_when_the_parent_is_not_the_justify_block`;
- M4 R2 refused when the parent is unknown: `vej_commit_vote_with_the_parent_unknown_is_not_held`;
- M5 R2 refused without a proposal: 6 tests incl. `vej_commit_vote_without_a_proposal_is_not_refused`;
- M6 native clears evidence on a view change: audit (a);
- M7 native optimistic vote restored: 7 tests;
- M8 relayed copies' justify ignored: `vej_commit_vote_links_through_a_relayed_copys_justify`;
- M9 rejoin gives the view up: `vej_rejoin_waits_for_the_parent_instead_of_timing_out`;
- M10 orchestrator reports the parent only on H2: `native_vote_waits_for_the_eager_import_and_its_parent`.
Not covered by a test: the dropped native parentless send (a forged-envelope
flood); its removal is checked by review.

Status: review fixes done; local CI and n42-52 approval pending.

## Follow-up: delta-review lows (branch fix/vote-extends-justify-followup)

Delta review of 50b16653..5b8acfc5 (integration d47a746d): merge, no blocker.
Notes: `/data/n42-build/audit-notes/n42-26-pr166-delta-review-5b8acfc5.md`.
Three low items, fixed on a follow-up branch off d47a746d:

- **LOW-1, N4 on every Round-1 release.** The vote in `process_proposal`
  (evidence already present) and the AM42 rejoin vote did not re-run
  `deferred_vote_is_safe`. If a release was withheld because the lock rose
  above the first justify, a relayed copy with a justify at or above the new
  lock (or the rejoin) released it anyway: `extends_justify` checks only the
  first copy's justify block. Both gates now also require
  `deferred_vote_is_safe`. This was pre-existing on gov5/P1 and became
  reachable on native with #166.
  - Tests: `n4_a_relayed_copy_does_not_release_a_withheld_vote`,
    `n4_the_rejoin_does_not_release_a_withheld_vote`.
  - Mutations: removing either gate fails its test.
- **LOW-2, `N42_COLOCATED_VOTE`.** Under a genesis justify (the first view)
  `extends_justify` returned true without a parent, so the cached-data
  parentless report still released a native vote with the knob on.
  - Chosen fix: a genesis justify now also needs a known parent. Parentless
    evidence releases no vote anywhere, on every profile, and the knob stays
    a measurement route that releases nothing.
  - Considered: a `cfg(test)` gate on the knob. It is not observable by any
    test, and the variable is listed in Profile 1's forbidden set; the engine
    rule covers every path.
  - The AM42 rejoin waits (`AwaitingProposal`) whenever the parent is not
    known, genesis justify included.
  - Five tests that fed genesis-justify blocks parentless now report a parent.
  - New tests: `genesis_justify_vote_waits_for_a_parent_too`,
    `genesis_justify_rejoin_waits_for_a_parent`.
  - Mutations: returning true on a genesis justify fails both tests;
    restoring the old rejoin condition fails the rejoin test.
- **LOW-3, docs.** The `vote_rules.rs` table now describes the R2 ancestry
  row as it is: refused only on a known parent that is none of the copies'
  justify blocks, otherwise signed. The Round-1 row now states the genesis
  justify and N4. Documentation only, no test.

Normal starts are not stopped (n42-52 asked for proof). The first block is
voted once its import reports the parent:
- fresh genesis, native:
  `start_native_fresh_genesis_votes_the_first_block` (engine) and
  `native_fresh_genesis_first_block_is_voted_on_its_eager_import`
  (orchestrator, through `handle_eager_import_done`);
- fresh genesis, Profile 1: `start_profile1_fresh_genesis_votes_the_first_block`;
- restore from a checkpoint anchor with its QC, native and Profile 1:
  `start_restored_from_an_anchor_qc_votes_the_first_block`;
- restore from a CP1 bundle without a QC (genesis justify), native and
  Profile 1: `start_restored_from_a_bundle_without_a_qc_votes_the_first_block`.

Mutation: if a genesis justify never votes, the three genesis-justify tests
and the orchestrator test fail.

Open issue recorded in `docs/01-System-Architecture.md` (Open issues, item 3):
a native follower casts no R1 in a view after a Syncing eager import
(liveness). Deferred by n42-52 on 2026-12-09.

Status: done. #166 merged as d47a746d; this branch is based on it.
