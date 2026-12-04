# devlog-240: no seal or publication before the engine proposes (P1 seal-level equivocation)

Date: 2026-12-04. Branch `fix/p1-no-seal-before-propose` (base main `369cc5d5`).

## Incident

On Profile 1 the leader BLS-seals the block header (B2: the view's leader
signs sealHash; `profile1_header.rs` `seal_key`, `execution_bridge.rs`
`profile1_seal_key`). Key 3, leader of view 14,702,201, sealed and published
two different blocks for that view, both at or below its floors:

| Run | Log | Time (UTC) | Block | Engine refusal at BlockReady |
|-----|-----|------------|-------|------------------------------|
| 1 | `mxcp1s/v3/node.log` | Timeout sent 07:45:04.034Z; build 07:45:06.109Z; `N42_BROADCAST` 07:45:06.1238Z; BlockReady 07:45:06.1264Z | `0x8d5d1afa8b88c21a74cf3d0a6393e0c084747d5686acb8bc28d4f4c16e9781dd` | `not proposing in a view this node sent a Timeout in (E7a) view=14702201` |
| 2 | `mxcp1/v3/node-t0.log` | restart 09:07:05Z (snapshot view 14,702,201, operator floor 14,702,208); build 09:07:22.002Z; `N42_BROADCAST` 09:07:22.0178Z; BlockReady 09:07:22.0207Z | `0x9b2d5d65624df1298adb2101713654d709c0e9137b040b93a1064410f87525f3` | `not proposing at or below the persisted restart view (AM38) view=14702201 floor=14702201` |

No HotStuff Proposal was signed, but both sealed headers carry key 3's
signature for view 14,702,201, and other clients received and applied the
second. That is equivocation at the seal level.

## Cause

The orchestrator decided to build, sealed and published without asking the
engine; the engine's rules were applied only at the very end:

1. `do_trigger_payload_build_on` (main `execution_bridge.rs:334`) started the
   build with only the `last_voted_view >= view` duplicate guard
   (`:414`); no vote floor, E7a, AM38, AM43 or catch-up check.
2. `handle_built_payload` sealed the header (`seal_built_payload_for_profile1`,
   `:2143`), started the local import (`:2240`), broadcast the body
   (`broadcast_block_data` `:2434`), the blob sidecars (`:2450`) and the Gov5
   copy (`:2505`, late copy `:2473`), and only then sent `BlockReady`
   (`:2581`, `mod.rs:3407`).
3. The engine refused in `on_block_ready` (main `proposal.rs:147-174`: AM38
   `:152`, AM43 `:163`, E7a `:173`), after the sealed block had left the node.

Nothing durable recorded that the leader had sealed in the view either: the
leader's self-vote watermark (`proposal.rs:280`) was written only once the
Proposal was signed, so a restart had no record of a seal it published.

## Fix

Leader path order: `engine.may_propose(view)` -> durable reservation (fsync)
-> build -> seal permit -> seal -> `BlockReady` (the engine signs the
Proposal) -> publish permit -> body, sidecars, Gov5 copy -> eager import.

- **One rule set** (`crates/n42-consensus/src/protocol/propose_gate.rs`):
  `ConsensusEngine::may_propose(view) -> Result<(), ProposeRefusal>` is pure
  and holds every check (current view, AM34, leader, AM38 restart floor, AM43
  abstain, vote floor = operator / CP1 / V14-1 floor, E7a, AM42 catch-up,
  journalled vote `view <= last_voted_view`, phase). `on_block_ready`
  (`proposal.rs:138`) uses exactly it, so the pre-build query and the final
  decision cannot drift.
- **Durable reservation** (`propose_gate.rs` `reserve_proposal`): after
  `may_propose`, writes the view entry and the vote log's Round-1 watermark
  (`vote_log.bin`, fsync) for the view. A leader always self-votes on its own
  proposal, so "proposed or sealed in v" implies "voted in v"; the existing
  watermark is the proposal watermark, now written before the build. No file
  format change. On restart it is restored as `last_voted_view` and
  `may_propose` refuses every view at or below it. Idempotent within the view
  (build retries). `on_block_ready` reserves first if no caller did
  (`proposal.rs:145`); the leader self-vote only records the vote in memory
  and refuses to sign without the reservation (`proposal.rs:246`).
- **Pre-build gate** (`execution_bridge.rs` `refuse_leader_build` `:755`,
  called at `:362` and in `build_on_output` `:676`; `reserve_leader_view`
  `:788`, called at `:533` before the forkchoice build). On Profile 1 a build
  ahead of its view (`N42_BUILD_ON_SEAL` family, forbidden on P1 anyway) is
  refused, because the block would be sealed before its view could be checked.
- **Seal permit** (`mod.rs` `handle_seal_check` `:3367`, asked from
  `handle_built_payload` at `execution_bridge.rs:2225`): the build task asks
  before it signs the Profile-1 header; granted only for the current view's
  LockedQC build with the view change persisted, and when the engine grants
  the seal (`ConsensusEngine::grant_seal`, `propose_gate.rs:192`):
  `may_propose` OK, the view reserved, and no other built block sealed in
  the view by this process. One seal per key per view therefore holds within
  the process too: if the first sealed block's emit ends early (leader
  validation not Valid, serialization or native-header failure, a bad-block
  skip), a same-view rebuild (build-timer retry, the deferred-finalization
  "leader for next view" trigger) is refused at build start
  (`refuse_leader_build`, `AlreadySealed`) and at the seal permit.
- **Publish permit** (`orchestrator/publish_gate.rs`; asked at
  `execution_bridge.rs:2600`, answered by `handle_payload_build_ready`
  `mod.rs:3347` / `propose_built_payload` `:3389`): granted only if the engine
  signed the Proposal for exactly this block (`proposed_block(view)`), also
  when `process_event(BlockReady)` returns an error after the Proposal was
  emitted (`mod.rs:3480`), so a signed proposal never goes out bodiless.
  Every body path (block data direct and gossip, blob sidecars, Gov5 copy,
  late Gov5 copy, leader payload feedback) and the eager import come after
  it. A held ahead payload is answered when its view starts; one that is
  replaced, dropped with its parent, or cleared on a view this node does not
  lead is refused at once (`refuse_held_payloads` `mod.rs:3490`); an
  unanswered request is refused after 60 s.
- **Local records after the permit** (`execution_bridge.rs:2619`): on H2 the
  leader still validates the sealed block with `new_payload` before asking
  for the proposal (H2 rule: no proposal before `Valid`), so the block does
  sit in the local reth tree. That insert is not canonical (no forkchoice
  update names it). Everything that reports or uses it waits for the
  permit: the eager-validated mark, the eager import completion (which files
  the block number and timestamp and tells the engine the block is imported,
  `record_eager_import_completion`), and the build-ahead `OwnBlockSealed` /
  `OwnBlockValidated` reports (which can make the block the EL head).

The Gov5 copy is still encoded beside serialization and validation; only the
sends and the local reports moved after the permit.

### Why the sealed block is validated, not the unsealed one

Validating the unsealed builder payload and sealing afterwards was checked
and rejected. The seal changes the block hash and the header content: on
Profile 1 the sealed header carries the parent's execution result (A10/AM25:
state root, receipts root, bloom, gas, requests hash) instead of the block's
own, plus the view, the header QC and the BLS signature in the extra data.
reth's Profile-1 import gate validates exactly that 24-element header, so
the unsealed payload is not a valid Profile-1 block and its validation would
not stand for the sealed one; the builder-output cache (`rekey_gov5_built`)
is keyed for reuse under the sealed hash for the same reason. The leader
therefore still runs `new_payload` on the sealed block before asking for the
proposal, and the block may sit in reth's engine tree. The fix keeps it
unobtainable instead (below).

### Serving audit: a refused sealed block is not obtainable

gov5 fetches missing bodies by hash (`block_by_hash/1`) from any peer, the
leader included. Every interface was checked; the mechanism for each:

- **reth engine tree.** `new_payload` without a forkchoice update leaves the
  block non-canonical. reth's providers (`BlockchainProvider` /
  `ConsistentProvider`) answer blocks and headers from the canonical
  in-memory chain and the database only; `set_pending_block` is called only
  in reth's own tests. The one N42 patch reaching non-canonical tree blocks,
  `executed_state_by_block_hash` (`reth-pre-canonical-block-state`), returns
  state, and only to the follower import and the deferred check. A refused
  block is never named by a forkchoice update: the leader's builds name the
  LockedQC parent, finalize names committed blocks, and the build-ahead head
  announcement (`OwnBlockValidated`) now follows the publish permit.
- **eth / debug RPC** (`eth_getBlockByHash`, `eth_getHeaderByHash`,
  `eth_getBlockByNumber("latest")`, `debug_getRaw*`, `debug_trace*` and the
  N42 trace cache, which fills from reth's own handler): canonical provider
  reads, as above. `"pending"` is reth's own pending build from the pool on
  the canonical head, never this block.
- **`n42_nativeHeader`** (`n42-node/src/rpc.rs`) read the process-wide
  header registry, which the seal fills. Changed: the seal now remembers the
  header *withheld* in the same registry step
  (`remember_withheld_gov5_native_header`, `n42-network/src/gov5_block.rs`);
  the RPC reads `servable_gov5_native_header_rlp`, which skips withheld
  headers; the publish permit releases the header, and any other end of the
  emit forgets it (`WithheldSeal` guard in `handle_built_payload`).
- **Native header store** (durable, `native_header_store.rs`): written by
  `spawn_native_header_persister` (`bin/n42-node/src/main.rs`) from
  canonical-state notifications and canonical sweeps only.
- **`block_by_hash/1`** (`n42-network/src/service.rs`
  `handle_gov5_block_by_hash_event`): the recent served-block cache, then the
  persistent reader. The cache holds received peer blocks and this node's own
  block only through `NetworkCommand::BroadcastGov5Block`, sent after the
  publish permit. The persistent reader (`main.rs` `with_hash_reader`) serves
  a hash only if `block_hash(number) == hash`, i.e. canonical.
- **`bodies_by_range/1,2`, `commit_qc/1`**: canonical chain by number; a
  participant's reader stops at the committed tip.
- **State sync** (`state_mgmt.rs` `handle_sync_request`): committed blocks
  and their committed lineage only.
- **Block journal** (AM35): block data is appended only from the leader's
  own copy (`leader_payload_tx`), sent by `broadcast_block_data` after the
  permit; the pre-permit `note_lineage` is in-memory metadata (hash, parent,
  number), not a block.
- **Block data, blob sidecars**: pushed only, never served on request; both
  after the permit.

Two builds in one view: only one built block gets the seal permit
(`grant_seal`), so a second sealed block cannot exist; two builds with the
same content seal to the same header and hash. Only
`proposed_block(view) == hash` is published.

Latency: `n42_leader_emit_stage_ms{stage="publish_permit"}` (wait for the
proposal) and `{stage="to_publish"}` (emit start to the first send) measure
the added broadcast latency live; a unit bench of a mock EL would not show
the real validation time.

### Gov5 ordering and failure semantics

The Proposal is now signed before the Gov5 reliable push, and a failed Gov5
push no longer withholds the proposal (it is logged and the emit ends). This
is what `N42_GOV5_COPY_LATE=1` already did; it is now the only order. Gov5
members receive the body right after the proposal that names it.

### Performance note

On the P1/H2 critical path the body broadcast now waits for the engine's
Proposal, which waits for the leader's `new_payload(Valid)`. Before, the
transfer overlapped that validation. The proposal and the body leave
together, proposal first. A Profile-1 leader also pays one extra loop round
trip for the seal permit. A mixed gate (n42-26 with gov5 members) and a perf
measurement are needed before relying on old cycle numbers.

## Tests

`crates/n42-consensus/src/protocol/propose_gate.rs` (engine, 8):
`may_propose_allows_a_fresh_leader_view`,
`may_propose_refuses_every_rule_the_block_ready_path_applies`,
`block_ready_refuses_where_may_propose_refuses_and_signs_nothing`,
`reservation_is_durable_before_the_proposal_and_self_vote`,
`block_ready_without_a_prior_reservation_reserves_before_signing`,
`a_restart_after_a_reservation_never_proposes_in_that_view`,
`the_self_vote_obeys_the_vote_floor`.

`crates/n42-consensus-service/src/orchestrator/tests/p1_no_seal_before_propose.rs`
(orchestrator, 10; the emit path runs `handle_built_payload` with the
orchestrator answering permits, a mock network records every body copy):
`run1_a_timeout_in_the_view_means_no_build_no_seal_no_publication`,
`control_a_fresh_leader_view_reserves_builds_proposes_and_publishes`,
`the_durable_reservation_precedes_the_build_and_the_proposal` (one call log
holds the fsync'd journal writes and the EL calls: reservation < build <
import; one vote write in total),
`the_engine_refusing_after_the_build_publishes_nothing`,
`run2_restart_never_seals_at_or_below_the_journal_and_floor_and_proceeds_above`
(real `FileVoteLog`; restart with floor 9 above the reserved view 2: no
build, seal or publication at 2 or 6, view 10 proceeds),
`the_self_vote_obeys_the_floor_and_follows_the_reservation`, and on the
H2 + Profile-1 route (`h2_v4_participant = true`, a seal key; the real seal,
local validation and Gov5 encoding run; the harness asserts at the publish
permit that nothing left and nothing was reported imported):
`h2_p1_a_sealed_block_is_published_and_reported_only_after_the_proposal`,
`h2_p1_a_refused_sealed_block_never_leaves_is_never_reported_or_served`
(Timeout between seal and proposal: validated locally, but no copy, no
import report, never a forkchoice head, so neither the serving cache nor
the canonical readers can serve it),
`h2_p1_a_failed_emit_after_the_seal_never_seals_a_second_block_in_the_view`
(B1 sealed, its validation Invalid; the same-view rebuild is not started and
B2's seal permit is refused).
`refused_view_the_sealed_hash_is_not_obtainable_by_any_interface`
(network copies, forkchoice heads, the header registry and its serving
lookup, committed blocks, block-data caches, journal feed); the H2 + P1
harness also asserts at the publish-permit request that the sealed header is
readable by the node but not servable.
Engine: `one_seal_per_view_within_the_process`. `n42-consensus`
`gov5_native_header` test
`a_withheld_sealed_header_is_never_served_and_forgotten_unless_released`;
`n42-node` `rpc` test `native_header_rpc_never_serves_a_withheld_sealed_header`.
`publish_gate.rs` unit tests (2).

Results: `cargo clippy --all-targets -- -D warnings` clean;
`cargo test -p n42-consensus -p n42-consensus-service -p n42-network` 1350
passed, 0 failed; `cargo test -p n42-node --lib` 340 passed;
`cargo test -p n42-node --test profile1_import` 6 passed.

## Mutations

Each guard reverted alone; the named tests fail, all pass when restored.

| # | Mutation | Failing tests |
|---|----------|---------------|
| M1 | `may_propose` without the E7a check | engine: refuses_every_rule, block_ready_refuses; orchestrator: run1 |
| M2 | `may_propose` without the vote-floor check | engine: self_vote_obeys_the_vote_floor, refuses_every_rule, block_ready_refuses; orchestrator: self_vote, run2 |
| M3 | `may_propose` without the journalled-vote check | engine: restart_after_a_reservation, reservation_is_durable, refuses_every_rule |
| M4 | `reserve_proposal` without the fsync'd watermark | engine: restart_after_a_reservation, reservation_is_durable, block_ready_without_a_prior_reservation; orchestrator: run2, reservation_precedes |
| M5 | pre-build query ignored (`refuse_leader_build`) | orchestrator: run1 |
| M6 | no reservation before the build | orchestrator: control, run2, self_vote, reservation_precedes |
| M7 | seal permit always granted | orchestrator: run1, run2, refusing_after_the_build, reservation_precedes |
| M8 | publish permit ignored in the build task | orchestrator: run1, run2, refusing_after_the_build |
| M9 | publish permit granted whatever the engine did | orchestrator: run1, run2, refusing_after_the_build |
| M10 | self-vote without the reservation (both the `on_block_ready` reservation and the self-vote check removed) | engine: block_ready_without_a_prior_reservation |
| M11 | `grant_seal` allows a second block in the view | engine: one_seal_per_view; orchestrator: h2_p1_failed_emit |
| M12 | build start ignores a seal already granted in the view | orchestrator: h2_p1_failed_emit |
| M13 | eager import completion reported before the permit | orchestrator: h2_p1_published_after, h2_p1_refused |
| M14 | the unreleased sealed header is not forgotten | orchestrator: refused_view_not_obtainable |
| M15 | the seal remembers the header servable | orchestrator: h2_p1_published_after, h2_p1_refused, refused_view_not_obtainable |
| M16 | `n42_nativeHeader` reads the unfiltered registry | n42-node rpc: never_serves_a_withheld_sealed_header |

M5 now returns before both the `may_propose` and the sealed-view check:
run1, h2_p1_failed_emit fail. Not covered by a mutation: the
`process_event` error path of the publish permit (needs an engine error
after the Proposal) and the refusal of dropped held payloads (build-ahead,
non-P1).

## Follow-up: the seal mark is released when nothing was sealed

`grant_seal` recorded the view's seal mark when the seal permit was
answered, before any header was sealed. If the emit then ended unsealed
(the parent's execution result not filed yet, a seal error, any return
before the seal), the view stayed marked, the pacemaker's retry once the
parent was executed was refused as `AlreadySealed`, and the leader lost the
view to a timeout.

The mark now has two states (`sealed_block` + `seal_in_flight` in
`state_machine.rs`):

- **Held** (`grant_seal`, `propose_gate.rs`): exclusive. While a task holds
  the permit no other request gets one, for the same block too
  (`ProposeRefusal::SealInFlight`).
- **Final** (`confirm_seal`): the header was sealed. Any other block in the
  view is refused (`AlreadySealed`), as before; the same block may be asked
  for again (identical content, same hash).
- **Released** (`abort_seal`): only a held mark matching `(view, block)` is
  cleared; a final mark, another block's or another view's is kept.

The holder reports through a guard (`SealPermit`, `execution_bridge.rs`),
created when the permit is granted. `seal_permit.sealed()` is called
synchronously the moment `seal_built_payload_for_profile1` returns `Ok`, so
the guard's drop sends `ReadyKind::SealConfirmed`; on every other end of the
task the drop sends `ReadyKind::SealAborted`. Exactly one report per permit,
from its holder only, on the same ordered channel as its other messages.
The orchestrator applies it (`handle_seal_report`, `mod.rs`). A permit the
loop grants after the task stopped waiting (`decide` finds no waiter) is
released on the spot (`handle_seal_check`). A clear after a seal is
impossible: the confirmation is the only report sent after `Ok`, and
`abort_seal` never clears a confirmed mark.

Tests: engine `a_seal_permit_released_without_a_seal_frees_the_view`, the
updated `one_seal_per_view_within_the_process` (exclusive while held, final
after the seal), orchestrator
`h2_p1_a_late_parent_result_releases_the_seal_and_the_retry_seals_once` (the
first emit ends unsealed, the retry after the parent is executed seals
exactly one block, which is proposed and published; the mark is then final).
`h2_p1_a_failed_emit_after_the_seal_never_seals_a_second_block_in_the_view`
still passes.

| Mutation | Change | Failing tests |
|---|---|---|
| M17 | `abort_seal` never clears the mark | engine released_frees_the_view; orchestrator late_parent_retry |
| M18 | the permit guard drops without a release | orchestrator late_parent_retry |
| M19 | a seal is reported as a release | orchestrator failed_emit_after_seal, late_parent_retry |

Left for later: `on_block_ready` sets `last_proposal` before emitting the
Proposal (`proposal.rs`), so a dropped Proposal could still let the body
out.

## Status

- [x] pure `may_propose` shared by the pre-build query and `BlockReady`
- [x] durable reservation before the build; restart never re-seals
- [x] seal permit before the Profile-1 seal
- [x] publish permit before every body path and the eager import
- [x] leader self-vote after the reservation, under the same floors
- [x] one seal per key per view within the process
- [x] seal mark released when the emit ends unsealed; final once sealed
- [x] local import reports and build-ahead reports after the permit
- [x] serving audit: no unpermitted sealed block is served; sealed headers
      withheld until the permit, forgotten otherwise
- [x] tests and mutations

## Next

- Mixed gate with gov5 members (Gov5 copy now after the proposal).
- Measure the cycle cost of the serialized validation -> proposal -> body
  order on the perf lanes; if it matters, sign the Proposal before
  `new_payload(Valid)` and hold only its release, keeping body after
  acceptance.
- Build-ahead routes (non-P1 only) now hold the body of an ahead block until
  its view's Proposal; the ahead child build itself is unchanged.

## Follow-up 2: a confirmed seal is final, confirmed at the signature

Review findings after #115 (branch `fix/p1-seal-once-confirmed`).

### Same built block re-granted after a confirmed seal

`grant_seal` returned `Ok` again for the same built (pre-seal) hash once
the seal was confirmed, on the reasoning that identical content seals to
the same hash. That reasoning was wrong: the sealed header's extra data
carries the header QC, which the retry reads afresh, so a retry with the
same payload could sign a second, different header in the view. Now a view
with a confirmed (or held) mark refuses every further permit
(`propose_gate.rs` `grant_seal`): a retry does nothing. Reusing the already
sealed header was the alternative; it would need the sealed block kept
after a failed emit, and the view's proposal cannot be made after such a
failure anyway in the common case (the emit failed on validation).

### The mark is confirmed when the signature exists

The seal mark used to be confirmed when `seal_built_payload_for_profile1`
returned `Ok`. A panic inside it after the signature (for example after
`remember_withheld_gov5_native_header`) dropped the `SealPermit` unmarked,
which released the view while a signed header existed. Now
`seal_built_payload_for_profile1_signed` (`n42-network/src/gov5_block.rs`)
calls `on_signed` right after `Profile1Header::seal` and before the header
is remembered anywhere; the leader passes `|| seal_permit.mark_signed()`
(`execution_bridge.rs`), so the permit's drop, normal or by unwinding,
reports `SealConfirmed` from that point on. The old entry point stays as a
wrapper with a no-op callback (tests, tools).

### Restart

The marks are memory-only, and none is needed after a restart. Any held or
confirmed mark implies `reserve_proposal(view)` succeeded first
(`grant_seal` requires `proposal_reserved_view == view`), and that wrote
and fsynced the vote-log R1 watermark `view` before setting it
(`propose_gate.rs` `reserve_proposal`). A restart restores
`last_voted_view = max(snapshot, vote log)` (`bin/n42-node/src/main.rs`),
or refuses to start fresh with a non-empty vote log, and `may_propose`
refuses `view <= last_voted_view` (`AlreadyVoted`). So the view can never
be granted a seal again (`a_restart_after_a_reservation_never_proposes_in_that_view`).

### Deferred

- A task cancelled between `decide(true)` and the creation of its
  `SealPermit` guard leaves the view's mark held; the view then ends by
  timeout. No await separates the answer from the guard, so it takes an
  abort of the task while it waits, or the grant racing the 60 s permit
  timeout (the answer sent just before the waiting future is dropped).
- No test covers a full report channel (the report is retried by a spawned
  send).

### Tests and mutations

New: `the_signature_is_reported_before_the_header_is_remembered` (a signing
call that panics right after the signature leaves no remembered header),
`h2_p1_a_confirmed_seal_is_never_granted_again_for_the_same_built_block`,
`seal_permit_tests::a_panic_after_the_signature_confirms_the_seal`; updated
`one_seal_per_view_within_the_process`.

| Mutation | Change | Failing tests |
|---|---|---|
| M20 | same built block re-granted after a confirmed seal | engine one_seal_per_view; orchestrator confirmed_seal_never_granted_again |
| M21 | `on_signed` after the header is remembered | orchestrator signature_reported_before_remembered |
| M22 | `mark_signed` does nothing | seal_permit panic test, failed_emit_after_seal, confirmed_seal_never_granted_again, late_parent_retry |
| M23 | the leader passes a no-op `on_signed` | failed_emit_after_seal, confirmed_seal_never_granted_again, late_parent_retry |
