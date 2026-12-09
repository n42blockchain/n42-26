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
- Rule A (ruled by n42-52, relayed by rs): "A proposal with justify.view >= proposal.view is REJECTED (no vote, no
  vote journal, no lock-only update). Its VERIFIED justify QC is then handed to the same path as a standalone QC
  (as from a Timeout/NewView), which moves the node to qc.view + 1 when qc.view >= its current view (AM38 item 1).
  Stateless ingress rejection (AM36-5) drops the whole message, QC included."
- Rule A made STRICT (coordinator ruling, after the second commit): the QC moves the view only when
  qc.view > current view V. At qc.view == V there is no view move and no timeout-count reset: the QC is handled in
  place (verified, adopted as the lock if above it), as below V. Reason: PrepareQC(V) is public, and ">=" would let
  anyone push a node out of V's commit round before its CommitVote or the CommitQC.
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
proposal's justify QC view is not below the proposal view (justify QC view N)" }`. Nothing is done for the
proposal itself: no vote, no vote journal entry, no lock update from it, no buffering, no equivocation-tracker
entry. The refusal is decided first; then its justify QC is handed on (rule A, below) and the refusal is
returned whatever that does. It is called from two places:

1. First thing in `process_message_inner`, before the message's view is compared with the engine's. Every message
   enters there (`process_event`, `process_authenticated_message`), so the check precedes the three branches that
   used the QC: the future-view branch (QC jump, then buffering), the stale branch (`adopt_late_qcs`,
   `recover_late_committed_proposal`) and the current-view dispatch.
2. In `process_proposal`, after the view comparison and before anything else. The replay of the future-view
   buffer in `advance_to_view_reserved` calls `dispatch_message` directly, not `process_message_inner`, so this is
   the check a replayed proposal meets. A proposal of this kind cannot enter the buffer any more; the second call
   keeps the rule true for whatever reaches `process_proposal`.

Rule A, the QC inside the refused proposal: `embedded_qc_of_rejected_proposal(qc, proposal_view)` sends it the
way a QC received on its own goes, through existing code and with its verification:

- view 0 (the genesis QC): skipped;
- view at or below the current view V: in place, `adopt_qc_if_higher(qc, false)`, the adoption a late Timeout's
  high QC gets (AM38 item 1) and the same as a current-view Timeout's high QC (`process_timeout_with` adopts it
  when `high_qc.view <= view`). It verifies the QC itself (either domain; the function refuses only a QC above V,
  at or below the lock, or of view 0, so a QC of V is verified) and adopts it as the lock when above it. The view
  and the timeout count `c` are not touched on this path;
- view above V: verified first with `verify_qc_any_domain_or_known` (either domain, as the QC jump of a Timeout or
  NewView verifies it), then `jump_to_verified_qc`: lock and view move together to `qc.view + 1` through the
  normal view advance (entry record, timers, buffered replay; the jump resets `c`, as every QC jump does).

A QC that does not verify changes nothing; its error is only logged, so the caller always sees the AM36 refusal.
No path leaves a lock above the current view; a lock for V itself is allowed. The jump also takes a node out of
the restart state in which an honest leader proposes with a justify QC above its view (review L1, section 4).

The difference from `try_qc_view_jump`: that function returns the verification error of a forged QC on
Profile 1 (the message is refused for it). Here the message is already refused for AM36, so the error is logged
instead; verification, note and jump are otherwise the same calls.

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

One exception, found by the review of e601f8c4 (L1): after a restart the lock is the higher of the snapshot's
and `locked_qc.bin` (`higher_lock`, `bin/n42-node` main.rs), which can be above the snapshot view when the
snapshot of the lock's view failed to persist. If a TC at the lower view then forms, the leader of the next view
proposes with its own lock, at or above that view, and every engine refuses it. With the lock above the view
(restored at 6 with a lock of 8, or 7 with 9), rule A's jump takes each node holding the QC to `lock.view + 1`,
out of that state. With the lock for the view itself (restored at 6 with a lock of 6), the strict rule does not
move the node: it stays in 6 locked on QC(6), refuses the proposal, votes nothing, and leaves 6 the ordinary
way, by a TC for 6 (its own timer) or a QC/Decide for 6 from the others; the next leader's proposal over QC(6)
is then below its view and is voted. Under the earlier ">=" form this case jumped to 7 at once. Tests below. On
Profile 1 gossip and AM38 item 6 already refused such a proposal or its vote before this change.

On Profile 1 there is also an independent argument: AM38 item 6 has required `justify.view < header.view <=
proposal.view` for every vote, so no proposal with `justify.view >= proposal.view` could ever gather a vote, on
chain 94 or in any mixed round. All existing tests pass unchanged except the view-0 test named above.

Ruled at the same time and unchanged here: a Timeout's or a TC's HighQC view is not bounded by its view; no
check relating them is added anywhere (tests in section 5 pin the acceptance).

## 5. Tests

Engine (`protocol/state_machine.rs`, Profile-1 engine: H2-v4 signing, `VoteRules::PROFILE1`, real BLS QCs):

Every rule-A test checks the invariant lock.view <= current view first, right after the refusal.

- `a_proposal_whose_justify_is_not_below_its_view_is_refused`: 384 cases = 2 set sizes (4, 7) x 12 standings of
  the engine (proposal view 1, 5, 500; engine at the view with and without a vote already recorded there, two
  views above, two views below inside the buffering window, at view 3 beyond the window) x justify view v, v+1,
  v+3, 2^64-2 x prepare and commit domain x block imported before or after. Each: `Err(InvalidQC)` for AM36;
  view after = qc.view + 1 only when qc.view > the view, else unchanged; lock = max(lock, QC) for a QC that
  verifies (the QC here, the engine starting from the genesis lock); voted view, durable lock, buffer, equivocation tracker and vote log unchanged; no Vote,
  CommitVote or ExecuteBlock; import and the Checked verdict afterwards release no vote; the same bytes again are
  refused again and move nothing further. The engine is driven directly, so nothing depends on the orchestrator's
  AM38 item 6 check.
- `rule_a_a_a_qc_of_the_current_view_is_adopted_in_place`: QC(V) at view V with c = 3: no view move, no
  ViewChanged, lock = QC, c still 3, no vote.
- `rule_a_b_a_qc_above_the_proposal_view_moves_the_node_past_it`: QC(v + 3) above the view: node at v + 4.
- `rule_a_c_a_forged_qc_changes_nothing`: at, above and below the view: refused for AM36, view, lock, vote log
  and outputs unchanged.
- `rule_a_d_the_qc_goes_the_way_of_a_timeouts_high_qc`: seven standings (QC below, at and above the view), each
  against a twin engine that gets the same QC as the high QC of a Timeout (a late Timeout below the view, a
  Timeout for the current view at it, one beyond the window above it); both start with c = 2: same view, lock,
  durable lock and c; at equality also view and c unchanged.
- `rule_a_and_a_restarted_node_whose_lock_is_not_below_its_view`: review L1. Engine restored at view s with a
  lock at or above s, honest proposal with justify = that lock: refused, no vote. (6, 8) and (7, 9): node at
  lock.view + 1. (6, 6): node stays in 6 locked on QC(6); after a TC moves it to 7, the next leader's proposal
  over QC(6) is accepted and voted.
- `process_proposal_itself_refuses_a_justify_not_below_the_view`: the second call site.
- `a_buffered_proposal_is_checked_again_when_it_is_replayed`: a proposal placed in the future-view buffer is
  refused on replay when its view is entered; no vote; its QC is adopted in place (QC of the entered view) or
  moves the node on (a later QC).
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
- `profile1_direct_stream_hands_up_a_high_qc_at_or_above_the_view` (review L5): a Timeout (with and without a
  high TC), a Vote carrying a TC and a NewView whose HighQC view is at or above their view are all handed up.

Stateless rule (`gossipsub/profile1.rs`): `am36_a_high_qc_at_or_above_the_view_stays_in_range` (review L5): the
same three kinds with HighQC view v, v+1 and v+3 pass `h2_fields_in_range`.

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
- First commit e601f8c4 (QC handling held, dropped). Second commit 0a8eb751: rule A as first ruled (">="), the
  review's L1 and L5 tests, and the review's other points (helper verifies first and skips view 0; the 384-case
  expectations rewritten to the rule, not loosened). Third commit: rule A strict (">"), equality in place.
- `cargo test -p n42-consensus -p n42-network -p n42-consensus-service`: 1535 passed, 0 failed, 15 ignored.
  `cargo clippy --all-targets -- -D warnings` on the three: clean. rustfmt adds no diff on the touched files.
- Mutations on the third commit (throwaway worktree, never committed; whole `n42-consensus` lib suite, 449
  tests):

| Mutation | Failing tests |
| --- | --- |
| jump at equality again (`<` for `<=` in the helper's in-place condition) | 6: `rule_a_a_...`, `rule_a_d_...`, the L1 restart test, `..._is_refused`, `process_proposal_itself_...`, `a_buffered_proposal_...` |
| helper does nothing | 7: the same 6 and `rule_a_b_...` |
| helper raises the lock without the jump above the view | 6: `rule_a_b_...`, `rule_a_d_...`, the L1 restart test, `..._is_refused`, `process_proposal_itself_...`, `a_buffered_proposal_...` |
| helper jumps without verifying the QC | `rule_a_c_a_forged_qc_changes_nothing` only |

  The rows below were run on the second commit; the code they mutate is unchanged since.

| Mutation | Failing tests |
| --- | --- |
| no check in `process_message_inner` | `..._is_refused`, `rule_a_c_...`, `rule_a_d_...`, `test_engine_proposal_wrong_view` |
| no check in `process_proposal` | `process_proposal_itself_...`, `a_buffered_proposal_...` |
| `<=` for `<` in the check | 8: the refusal, replay, rule A a/c/d, L1 restart, `process_proposal_itself_...` and the view-0 test |
| direct-stream arm never taken | `profile1_direct_stream_drops_...` |
| direct-stream check on every profile | `the_direct_stream_range_check_is_profile1_only` |
| direct stream also refuses a Timeout with HighQC view >= its view | `profile1_direct_stream_hands_up_a_high_qc_...` |

  On e601f8c4 the `<=` mutation failed five tests, the fifth being the view-0 test (the first version of this
  table said four).
- Not done: an orchestrator-level test with the AM38 item 6 check off (needs a production test switch); the live
  multi-node path; the shared vector row rs will publish (not available yet).
- Next: the answer on section 6 (a separate amendment covers the lock-versus-view invariant); vendor rs's vector
  row; the first post-cutover pin set carries this fix.
