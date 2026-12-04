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
  `:781`, called at `:533` before the forkchoice build). On Profile 1 a build
  ahead of its view (`N42_BUILD_ON_SEAL` family, forbidden on P1 anyway) is
  refused, because the block would be sealed before its view could be checked.
- **Seal permit** (`mod.rs` `handle_seal_check` `:3365`, asked from
  `handle_built_payload` at `execution_bridge.rs:2218`): the build task asks
  before it signs the Profile-1 header; granted only for the current view's
  LockedQC build, `may_propose` OK, the view reserved, the view change
  persisted.
- **Publish permit** (`orchestrator/publish_gate.rs`; asked at
  `execution_bridge.rs:2638`, answered by `handle_payload_build_ready`
  `mod.rs:3347` / `propose_built_payload` `:3389`): granted only if the engine
  signed the Proposal for exactly this block (`proposed_block(view)`). Every
  body path (block data direct and gossip, blob sidecars, Gov5 copy, late Gov5
  copy, leader payload feedback) and the eager import come after it. A held
  ahead payload is answered when its view starts; a discarded one is refused;
  an unanswered request is refused after 60 s.

The Gov5 copy is still encoded beside serialization and validation, and the
H2 leader validation (`new_payload`, not canonical) still runs before
`BlockReady`; only the sends moved after the permit.

### Performance note

The body broadcast now waits for the engine's Proposal, which on H2 waits for
the leader's `new_payload(Valid)`. Before, the transfer overlapped that
validation. The proposal and the body now leave together, proposal first
(followers already handle that order: the late Gov5 copy route). A Profile-1
leader also pays one extra loop round trip for the seal permit. Measure on the
perf lanes before relying on old cycle numbers.

## Tests

`crates/n42-consensus/src/protocol/propose_gate.rs` (engine, 7):
`may_propose_allows_a_fresh_leader_view`,
`may_propose_refuses_every_rule_the_block_ready_path_applies`,
`block_ready_refuses_where_may_propose_refuses_and_signs_nothing`,
`reservation_is_durable_before_the_proposal_and_self_vote`,
`block_ready_without_a_prior_reservation_reserves_before_signing`,
`a_restart_after_a_reservation_never_proposes_in_that_view`,
`the_self_vote_obeys_the_vote_floor`.

`crates/n42-consensus-service/src/orchestrator/tests/p1_no_seal_before_propose.rs`
(orchestrator, 6; the emit path runs `handle_built_payload` with the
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
`the_self_vote_obeys_the_floor_and_follows_the_reservation`.
`publish_gate.rs` unit tests (2).

Results: `cargo clippy --all-targets -- -D warnings` clean;
`cargo test -p n42-consensus -p n42-consensus-service` 1014 passed, 0 failed.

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

## Status

- [x] pure `may_propose` shared by the pre-build query and `BlockReady`
- [x] durable reservation before the build; restart never re-seals
- [x] seal permit before the Profile-1 seal
- [x] publish permit before every body path and the eager import
- [x] leader self-vote after the reservation, under the same floors
- [x] tests and mutations

## Next

- Measure the cycle cost of the serialized validation -> proposal -> body
  order on the perf lanes; if it matters, sign the Proposal before
  `new_payload(Valid)` and hold only its release, keeping body after
  acceptance.
- Build-ahead routes (non-P1 only) now hold the body of an ahead block until
  its view's Proposal; the ahead child build itself is unchanged.
