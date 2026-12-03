# devlog-234: the cross-client `N42_DEFERRED_MISMATCH` line (2026-12-03)

Spec: n42-rs `docs/P1_INCLUDABILITY_DRAFT.md` section 13.2 ("Divergence detection: the common
mismatch line", normative for the next pins). Every client writes one stable logfmt line per
carried field in which header N+1 differs from this node's own execution of N:

```text
N42_DEFERRED_MISMATCH number=<N+1> hash=<0x> parent_number=<N> parent_hash=<0x> field=<state_root|receipts_root|logs_bloom|gas_used|requests_hash> carried=<v> own=<v> coinbase=<0x> leader_index=<u16> view=<u64>
```

## 1. Design decisions

- **One formatter.** `n42_consensus::deferred_mismatch::deferred_mismatch_lines` builds the
  lines and `log_deferred_mismatch` writes them; both refusing sites call it, so they are
  byte-identical. It lives in `n42-consensus` beside `ExecutedFields`, which both n42-node
  and n42-consensus-service already depend on.
- **Message text, not structured fields.** The whole line is the `tracing` message
  (`error!(target: "n42::deferred_mismatch", "{line}")`), so `grep N42_DEFERRED_MISMATCH` and
  `grep field=state_root` match whatever the subscriber's envelope (13.2 rule 6).
- **Values.** Hashes, roots and the coinbase are `hex::encode_prefixed` (0x, lowercase; not the
  EIP-55 `Display` of `Address`), `logs_bloom` is the full 256-byte hex, `gas_used` decimal.
  Field names are the spec's snake_case, independent of `first_difference`'s camelCase names
  (still used by the refusal reason and E12 evidence, unchanged).
- **Level.** 13.2 names no level; ERROR, the level of n42-26's existing import message the
  draft cites ("REJECTING block ...", ERROR, target `n42::qmdb`). The pre-vote site writes
  the line at ERROR too, beside its existing WARN "deferred check REFUSED the proposal".
- **View and leader.** The refusing code does not see the proposal: the pre-vote check runs
  on a payload, and the import runs inside reth's state-root job. Instead of changing the
  `ExecutionLayer::deferred_check` signature (and the retry bookkeeping that re-runs it), the
  consensus side notes `(view, leader_index)` per block hash in a bounded process-wide table
  (`note_proposal_context`, 256 entries) when block data of a proposal arrives
  (`handle_block_data`, before the deferred check and the eager import are spawned); both
  sites read it with `proposal_context(hash)`. The leader is the engine's leader schedule
  for the view (`ConsensusEngine::leader_index_of_view`, a new public wrapper). Range
  catch-up does not note anything, so its imports write `leader_index=unknown view=unknown`
  as 13.2 prescribes; a block seen first as a proposal keeps its noted context.
  Alternative considered: a `ProposalContext` argument on `deferred_check`; rejected as more
  churn (trait, mock, `DeferredCheckDone`, `RetriedDeferredCheck`) for the same data, and it
  would not reach the import site.

## 2. Sites (all comparisons of carried fields against own execution of the parent)

| Site | File | Proposal context |
|---|---|---|
| Pre-vote deferred check (`check_inner`, `deferred_fields`) | `crates/n42-node/src/el/deferred.rs` | noted by the proposal path |
| Import, QMDB state-root job (`finish_deferred`), also every range/catch-up import (they reach it through `new_payload`) | `crates/n42-node/src/qmdb_state_root.rs` | noted for proposals; `unknown` on range sync |

Not sites: `engine_validator.rs` compares the payload with its own remembered header (not with
own execution); `halt.rs::committed_block_verdict` is the E12 post-commit verdict, not a
refusal of N+1. Existing messages ("REJECTING block ...", "deferred check REFUSED the
proposal", "Round-1 vote withheld ...") are unchanged.

## 3. Tests

- `n42-consensus` `deferred_mismatch::tests::each_field_kind_has_its_exact_line` (exact bytes
  for each of the five fields), `one_line_per_field_and_the_unknown_form` (two fields -> two
  lines; `leader_index=unknown view=unknown`; a leader index above u16 is unknown),
  `a_noted_proposal_is_found_by_hash`.
- `n42-node` `tests/deferred_mismatch_line.rs`
  `the_pre_vote_check_writes_one_line_per_differing_field`: a real `DeferredChecker::check`
  refusal (`deferred_fields`) with state_root and gas_used wrong; captured lines equal the
  expected bytes with `leader_index=4 view=11`, and the unnoted block writes the unknown form.
- `n42-node` `tests/profile1_import.rs` `a_profile1_chain_imports_through_reth_and_becomes_canonical`:
  the tampered (wrong state root) block of each view is refused by reth's engine through the
  QMDB state-root job; the captured line is asserted exactly, with the noted context for
  view 2 and `unknown` for views 1 and 3.
- Capture: `tests/common/mismatch_log.rs`, a process-wide `tracing` subscriber keeping the
  message text under `n42::deferred_mismatch` (the import job runs on other threads), lines
  selected by block hash.

## 4. Status

- [x] shared formatter and writer, five field kinds, unknown form
- [x] pre-vote check site, import site (covers range catch-up)
- [x] view / leader from the proposal path
- [x] unit and integration tests; clippy `-D warnings` clean

## 5. Next

- The runbook's member table maps `coinbase` / `leader_index` to a client (13.2); once the
  pins carry this line, retire the interim watch item (rs `a874f8e17`, C8).
- Range catch-up knows a header or certificate view per block (`range_block_view`); noting it
  would fill `view` on catch-up imports if the coordinator wants that beyond 13.2's `unknown`.
