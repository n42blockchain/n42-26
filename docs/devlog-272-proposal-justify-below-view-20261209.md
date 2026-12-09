# devlog 272: a proposal's justify QC is for an earlier view, checked in the engine and on the direct stream (2026-12-09)

## 1. Finding

Probe of 2026-12-09 (`/data/n42-build/audit-notes/n42-26-justify-qc-view-probe-20261209.md`, main 2a8dd908 and
the pin's source 104df49c, identical on both): the consensus engine had no check that a proposal's justify QC is
for an earlier view than the proposal. A correctly signed proposal from the leader of view v whose justify QC was
a real QC of view v, or of a later view, handed straight to `ConsensusEngine::process_event`:

- returned `Ok`, and moved the in-memory lock to that QC (above the current view when the QC's view was above v);
- once its block was imported as a child of the QC's block, had the Round-1 vote journalled (`vote:v`) and emitted;
- on a later `PrepareQC(v, B)` gave a CommitVote and a durable lock at the QC's view;
- below the engine's view its QC was adopted as a late QC, above it the QC drove a QC jump.

Two things outside the engine stopped it on Profile 1. The gossip topics and `/rpc/consensus_msg` refuse such a
message statelessly (AM36 item 5, `h2_fields_in_range`). The orchestrator's AM38 item 6 header-view check
(`justify.view < header.view <= proposal.view`) drops every Round-1 vote for it, so no vote left the node. The
`hotstuff_direct` stream applied no AM36 rule, so the leader's peer could deliver such a proposal to the engine:
the node then abstained in v (the vote was journalled before it was dropped) and its lock had moved.

Severity (n42-52): hardening on Profile 1, where the second barrier held; a real gap on the legacy and devnet
lines, which have no header-view check behind the engine.

## 2. Ruling (n42-52, 2026-12-09, the same for the three clients)

- The engine check is explicit and unconditional (every mode and profile), before any state change.
- What becomes of the QC inside a refused proposal is HELD (owner directive relayed by n42-52): currently dropped,
  through the one helper `embedded_qc_of_rejected_proposal`; it could be switched to the standalone-QC path there.
- No check relating a Timeout's or a TC's HighQC view to its view is added anywhere; those stay accepted.
- The stateless AM36 item 5 rule applies on every ingress: gossip, rpc, direct streams, and the replay of the
  future-view buffer.
- The AM38 item 6 header-view check stays as the second barrier.
- Pin 104df49c: accepted for the cutover as a recorded single-barrier item (it needs a Byzantine leader among the
  seven validators holding a real QC of view >= v; no vote leaves the node; the effect is one lost vote and a lock
  raised to a real QC). Fixed in the first post-cutover pin set. This change is on main only.

## 3. Design

### 3.1 Engine

`ConsensusEngine::refuse_justify_not_below_view` (`protocol/proposal.rs`) is the single rejection point:
`justify_qc.view >= proposal.view` gives `ConsensusError::InvalidQC { view: proposal.view, reason: "AM36: a
proposal's justify QC view is not below the proposal view (justify QC view N)" }`. Nothing changes for the
proposal: no vote, no vote journal entry, no view move, no buffering, no equivocation-tracker entry. It is called
from two places:

1. First thing in `process_message_inner`, before the message's view is compared with the engine's. Every message
   enters there (`process_event`, `process_authenticated_message`), so the check precedes the three branches that
   used the QC: the future-view branch (QC jump, then buffering), the stale branch (`adopt_late_qcs`,
   `recover_late_committed_proposal`) and the current-view dispatch.
2. In `process_proposal`, after the view comparison and before anything else. The replay of the future-view
   buffer in `advance_to_view_reserved` calls `dispatch_message` directly, not `process_message_inner`, so this is
   the check a replayed proposal meets. A proposal of this kind cannot enter the buffer any more; the second call
   keeps the rule true for whatever reaches `process_proposal`.

The QC inside the refused proposal: held. `refuse_justify_not_below_view` hands it to
`embedded_qc_of_rejected_proposal(&mut self, qc)`, whose body is empty, so today the QC is dropped with the
message. The two options, for the ruling:

- Drop (current body): the proposal is malformed by AM36 item 5 and is already refused whole on the gossip topics,
  so engine and gossip agree; a real QC reaches the node through its own PrepareQC / Decide / Timeout /
  view-certificate paths.
- Treat it as a QC received on its own (verify, then late-QC adoption or QC jump): the engine's convention for
  other refused or late messages whose QC is self-authenticating (N7: a Timeout with a bad sender signature;
  AM38 item 1: late messages). Switching means filling in the helper and changing one test
  (`the_qc_of_a_refused_proposal_is_currently_dropped`); a mutation that makes the helper raise the lock fails
  that test and no other of the 445 in the crate.

Unconditional means the native profile too. The one visible change there: a proposal for view 0 with the genesis
QC (view 0) is now an error instead of a silently discarded stale message (`test_engine_proposal_wrong_view`).
View 0 is not a view of the protocol (`RoundState::new` starts at view 1).

### 3.2 Direct stream

`handle_gov5_hotstuff_direct_event` (`n42-network/src/service.rs`): on a Profile-1 service a decoded message that
fails `h2_fields_in_range` is not emitted as `NetworkEvent::Gov5H2Message`. It is counted
(`n42_profile1_h2_out_of_range_total`, `n42_gov5_h2_direct_rejected_total{reason="out_of_range"}`), logged and
answered like any other direct message. Gossip answers such a message with `Reject`, which lowers the sender's
gossip score; the direct stream has no score, and a malformed direct message was already only dropped and logged,
so the same is done here. The check is Profile-1 only, exactly as on the gossip topics (AM36 is a Profile-1 rule);
on the other lines the engine check of 3.1 is what refuses the proposal.

Ingress table for an H2 proposal after this change:

| Ingress | Stateless AM36 item 5 | Engine check |
| --- | --- | --- |
| gossip `hotstuff_consensus`, `hotstuff_v4` | yes (Profile 1; before) | yes |
| `/rpc/consensus_msg` | yes (before; a non-Timeout is dropped there anyway) | n/a |
| `hotstuff_direct` | yes (Profile 1; NEW) | yes |
| future-view buffer replay | n/a | yes (NEW) |
| native topics and channels | n/a | yes (NEW) |

## 4. Honest proposals are not affected

An honest leader proposes with `justify_qc = locked_qc` (`on_block_ready`), once per view (durable reservation).
Its lock is never for the view it proposes in or a later one:

- View 1 on a fresh chain: the lock is the genesis QC, view 0.
- A QC of view w moves a node to w + 1 (`jump_to_verified_qc`); a late QC is adopted only when its view is at most
  the current view; a Timeout's high QC is adopted only when its view is at most the current view.
- A lock for the current view v needs a QC of view v, which needs the leader's own proposal in v first.
- After a TC for view t the next view is `view_after_tc(t) > t` (also across a rotate-on-timeout window), and an
  honest quorum's Timeouts for t carry high QCs of view at most t.
- Catch-up and journal replay import blocks; they do not feed proposals to the engine (by code reading: the only
  callers that hand a proposal to the engine are the network message paths).

On Profile 1 there is also an independent argument: AM38 item 6 has required `justify.view < header.view <=
proposal.view` for every vote, so no proposal with `justify.view >= proposal.view` could ever gather a vote, on
chain 94 or in any mixed round. All existing tests pass unchanged except the view-0 test named above.

## 5. Tests

Engine (`protocol/state_machine.rs`, Profile-1 engine: H2-v4 signing, `VoteRules::PROFILE1`, real BLS QCs):

- `a_proposal_whose_justify_is_not_below_its_view_is_refused`: 384 cases = 2 set sizes (4, 7) x 12 standings of
  the engine (proposal view 1, 5, 500; engine at the view with and without a vote already recorded there, two
  views above, two views below inside the buffering window, at view 3 beyond the window) x justify view v, v+1,
  v+3, 2^64-2 x prepare and commit domain x block imported before or after. Each: `Err(InvalidQC)`; view, phase,
  voted view, buffer, equivocation tracker and vote log unchanged; no output; import and the Checked verdict
  afterwards release no Vote or CommitVote; the same bytes again are refused again. The lock is deliberately not
  asserted here. The engine is driven directly, so nothing depends on the orchestrator's AM38 item 6 check.
- `the_qc_of_a_refused_proposal_is_currently_dropped`: the current helper body only: lock and durable lock
  unchanged, engine at, below and above the proposal view.
- `process_proposal_itself_refuses_a_justify_not_below_the_view`: the second call site.
- `a_buffered_proposal_is_checked_again_when_it_is_replayed`: a proposal placed in the future-view buffer is
  refused on replay when its view is entered; no vote, no vote journal entry, no ExecuteBlock.
- `a_justify_below_the_view_is_accepted_and_voted`: justify view v-1, v-2 and 1 are accepted and voted, with no
  equivocation report.

The probe's 2120 combinations were inputs of the orchestrator's `check_profile1_header_view_bound` (proposal view
x justify view x header view), which the engine does not take; the engine cases above replace them. An
orchestrator-level test with the AM38 item 6 check switched off was not added: the check has no test switch and
adding one would be a production change.

Network (`service.rs`), over libp2p QUIC on loopback, a bare swarm as an authorized sender on `hotstuff_direct`:

- `profile1_direct_stream_drops_h2_messages_with_a_field_out_of_range`: of proposal(200, justify 200),
  proposal(201, justify 204), Decide(202, commit QC 201) and proposal(203, justify 202) only the last is handed up;
  all four are answered.
- `the_direct_stream_range_check_is_profile1_only`: off Profile 1 all four are handed up.

Mutation checks and totals: section 7.

## 6. Open question: the piggybacked `prepare_qc`

The probe also showed a proposal with a normal justify QC and a piggybacked `prepare_qc` of a view above the
proposal's putting the lock above the current view (no vote: N4). AM36 item 5 and `h2_fields_in_range` bound the
`prepare_qc` only to a certifiable view; they state no relation to the proposal view. No bound was invented here.
For n42-52: should a proposal's `prepare_qc` be bounded (for example `prepare_qc.view < proposal.view`), in all
three clients and in the stateless rule?

## 7. Status

- Production: `n42-consensus` (`proposal.rs`, `state_machine.rs`, one constant in `quorum.rs`) and `n42-network`
  (`service.rs`, the direct-stream arm). No wire, signing or persistence change.
- `cargo test -p n42-consensus -p n42-network -p n42-consensus-service`: 1529 passed, 0 failed, 15 ignored.
  `cargo clippy --all-targets -- -D warnings` on the three: clean. rustfmt adds no diff on the touched files.
- Mutations (throwaway worktree, never committed):

| Mutation | Failing tests |
| --- | --- |
| no check in `process_message_inner` | `..._is_refused`, `the_qc_..._currently_dropped` |
| no check in `process_proposal` | `process_proposal_itself_...`, `a_buffered_proposal_...` |
| `<=` for `<` in the check | those four |
| helper raises the lock to the QC | `the_qc_..._currently_dropped` only (444 others pass) |
| direct-stream arm never taken | `profile1_direct_stream_drops_...` |
| direct-stream check on every profile | `the_direct_stream_range_check_is_profile1_only` |

- Not done: an orchestrator-level test with the AM38 item 6 check off (needs a production test switch); the live
  multi-node path; the shared vector row rs will publish (not available yet).
- Next: the ruling on the held QC handling and on section 6; vendor rs's vector row; the first post-cutover pin
  set carries this fix.
