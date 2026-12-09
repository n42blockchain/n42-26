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
