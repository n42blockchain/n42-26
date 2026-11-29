# Devlog 209: no vote after a Timeout (E7a), journalled like a vote (2026-11-29)

Branch `fix/no-vote-after-timeout` (from `origin/main` 34c9867). Not merged.

## Rule

Standard E7a (n42-rs `docs/MIXED_PRODUCTION_STANDARD.md`, main 98cddc6d4, from the AM42 draft item 3):
"after sending Timeout(v) a node casts no Round-1 vote and no CommitVote in view v. The Timeout is
journalled like a vote (AM35 durability, AM38 item 9), so a restart keeps the rule." This is the
HotStuff-2 paper's rule (a party that gives up a view stops participating in it); Jolteon/DiemBFT do the
same.

## Problem

n42-26 only guarded votes with `proposal.view == current_view` and `may_vote_in(view)` =
`view > last_voted_view` (R2: `view > last_commit_voted_view`). `on_timeout` set `Phase::TimedOut`
and cleared `pending_proposal`, but a proposal arriving after the Timeout was stored again and voted.
A CU1 joiner log shows Timeout(10870) sent six times and then a vote in 10870.

## Design decisions

- **One floor, checked in the two vote guards.** `RoundState` gains `last_timeout_view`; both
  `may_vote_in` (R1) and `may_commit_vote_in` (R2) now also require `view > last_timeout_view`. Every
  vote emission path already goes through one of these two guards, so the rule cannot be missed by a
  path added later that keeps using them. Alternative considered: a check per call site; rejected
  because the import-gated, deferred-check and held-R2 paths would each need their own copy.
- **The CommitVote is covered.** E7a names it explicitly, and it follows from the paper: a Timeout is
  "I give up view v", and the R2 vote is a vote in view v. It matters for liveness of the TC path: the
  Timeout carries this node's lock as `high_qc`. If the node later received the PrepareQC(v), locked
  on it and commit-voted, a CommitQC(v) and a TC(v) could both form and the TC's highQC could sit below
  a lock held by correct members (AM38 item 1's hidden lock): the next leader would propose from the
  lower QC and those members would refuse it. Safety does not depend on it (locked members refuse any
  proposal whose justify is below their lock). The lock itself still moves on a PrepareQC after the
  Timeout; only the signature is withheld.
- **Leader proposal.** A leader that timed out in v is refused its self-vote, so it also does not sign
  a proposal in v (new check in `on_block_ready`). In process this was already blocked by the
  `Phase::WaitingForProposal` check; the explicit check also covers a restart whose journalled timeout
  view is above the snapshot's AM38 proposal floor.
- **Durability ordering.** `journal_timeout` raises the in-memory floor first (a failed fsync still
  leaves the node refusing votes in v), then fsyncs the vote log, and only then is the Timeout signed
  and broadcast. It runs on the first fire and on each repeat re-broadcast; a repeat rewrites the same
  value and retries a record whose fsync failed earlier. One fdatasync per timeout period is negligible.
- **Scope.** The re-broadcast period and an immediate timeout broadcast on entry (AM42 items 1-2) are
  not touched.

## Implementation

| File | Change |
|------|--------|
| `crates/n42-consensus/src/protocol/round.rs` | `last_timeout_view`, `timed_out_in`, `record_timeout`; guards in `may_vote_in` / `may_commit_vote_in`; debug asserts in `record_vote` / `record_commit_vote` use the full guards |
| `crates/n42-consensus/src/vote_log.rs` | `VoteLogWriter::record_timeout(view)` (required; fsync before return); `NoopVoteLog` implements it |
| `crates/n42-consensus/src/protocol/timeout.rs` | `journal_timeout` before both Timeout signatures in `on_timeout` (first fire and repeat) |
| `crates/n42-consensus/src/protocol/proposal.rs` | E7a refusal in `on_block_ready`; log text at the vote guards names E7a |
| `crates/n42-consensus/src/protocol/state_machine.rs` | `last_timeout_view()`, `set_timeout_floor(view)` (restart); tests |
| `crates/n42-consensus-service/src/persistence.rs` | vote log field at offset 16; `load_vote_log` / `VoteLogRecord`; `FileVoteLog::record_timeout` |
| `bin/n42-node/src/main.rs` | restart reads `load_vote_log` and calls `set_timeout_floor`; a fresh start refuses a non-zero timeout field without a snapshot, as it does for vote fields |

Vote sites and their guard (all now refuse views at or below the timeout floor):

- R1 follower vote `send_vote`: `proposal.rs:622` (`may_vote_in`); reached from `process_proposal`
  (optimistic), the import-gated release in `on_block_imported` (pre-check `proposal.rs:707`) and the
  Profile 1 deferred-check release in `on_block_checked` (pre-check `proposal.rs:779`).
- R1 leader self-vote in `on_block_ready`: `proposal.rs:160` (E7a, before signing the proposal) and
  `proposal.rs:253` (`may_vote_in`).
- R2 follower CommitVote in `process_prepare_qc`: `proposal.rs:560` (`may_commit_vote_in`), also the
  re-entry for a held PrepareQC from `on_block_imported` and `on_block_data_staged`.
- R2 leader self-vote `cast_leader_commit_self_vote`: `voting.rs:238`, also the held self-vote retry
  from `on_block_data_staged`.
- `persist_before_commit_vote` (the "commit vote released after durable lock" line) is only reached
  after one of the two R2 guards; `record_commit_vote` asserts it in debug builds.

## Persistence format

`vote_log.bin` grows from 16 to 24 bytes: u64 LE R1 view at 0, R2 view at 8, timeout view at 16. Each
field is overwritten in place and fdatasync'd. Backward compatible:

- 16-byte files (R1 + R2) load with timeout 0 ("no timeout"); `FileVoteLog::open` appends the zero field
  and syncs.
- 8-byte legacy files keep their conservative R2 = R1 migration and get timeout 0.
- Other lengths are still refused.
- `load_last_vote_views` keeps its `(R1, R2)` signature.
- The timeout record has its own qualification abort point, `timeout_persisted`, so kill tools that
  use `N42_QUALIFICATION_ABORT_AT=vote_persisted` still stop on votes only.

Downgrade note: a binary from before this change refuses a 24-byte vote log ("expected 0, 8, or 16
bytes"). Rolling back means truncating the file to 16 bytes, which drops only the timeout floor.

The JSON consensus snapshot is unchanged. The vote log is the authority for the floor, and a
snapshot never holds a timeout view.

## Tests

`n42-consensus` (lib, `protocol::state_machine::tests`):

- `e7a_no_round1_vote_after_timeout_in_the_view`: Timeout(1), a valid proposal for 1, no vote. Also a
  control without the timeout that votes, and a repeat fire with no vote.
- `e7a_import_gated_vote_is_not_released_after_timeout`: the CU1 shape. H2 import-gated proposal after
  the Timeout; the import releases no vote.
- `e7a_no_commit_vote_after_timeout_in_the_view`: PrepareQC(1) after Timeout(1) raises the lock but
  sends and persists no CommitVote. Also a control.
- `e7a_timeout_is_journalled_before_broadcast`: the vote-log record precedes each Timeout broadcast,
  first and repeat.
- `e7a_restored_timeout_floor_refuses_votes_and_proposal`: restart with `set_timeout_floor(1)`. The
  follower sends no R1 or R2 vote and the leader sends no proposal.
- `e7a_votes_in_the_next_view_after_a_tc`: Timeout(1), TC(1), view 2, the proposal for 2 is voted.

Removing the floor (mutation `timed_out_in` → false) fails the four refusal tests.

`n42-consensus-service`:

- `orchestrator::tests::e7a_timeout_vote_log::e7a_restart_after_timeout_still_refuses_to_vote_in_that_view`:
  real `FileVoteLog`. Timeout(1) is journalled. Restart as `bin/n42-node` does (`load_vote_log`,
  `with_recovered_state_and_vote_log`, `set_timeout_floor`). Proposal and PrepareQC for 1 produce no
  vote and the vote log is unchanged. A control restart without the floor votes.
- `persistence::tests::vote_log_records_timeout_view_e7a`, `vote_log_without_timeout_field_loads_as_no_timeout`
  (16- and 8-byte files), `vote_log_rejects_corrupt_lengths` (adds 23, 25 and 32 bytes).

Results: `cargo test -p n42-consensus -p n42-consensus-service --lib` passes (n42-consensus 314,
n42-consensus-service 409 + 7 ignored). `cargo test -p n42-consensus --test integration_test` passes (67).
`profile1_v6` passes (20). Clippy `-D warnings` on both crates is clean. `cargo check -p n42-node-bin` is
clean.

No existing test relied on voting after a timeout. `test_engine_timeout_clears_state` votes *before* the
timeout and is unaffected.

## Problems

- None in the build. `OrderingVoteLog` (test helper) now also labels Timeout broadcasts. No existing
  ordering test fires a timeout, so their expected lists are unchanged.

## Status

- [x] Floor in `RoundState`, both vote guards, leader proposal refusal
- [x] `VoteLogWriter::record_timeout`, journalled before every Timeout signature
- [x] 24-byte vote log, compatible with 8/16-byte files; restart restore in `bin/n42-node`
- [x] Unit, restart and compatibility tests; existing suites pass
- [ ] Not merged; no PR opened

## Next

- AM42 items 1-2 (announce on entry, re-broadcast at the base rate) and item 3's standing-proposal
  re-drive are separate changes.
- Fill in n42-26's "Current behaviour" line for AM42 / E7a in the standard once this branch is merged.
- CU1 rerun: a joiner's Timeout(v) must no longer be followed by a vote in v.

---

# Part 2: AM42 rejoin entry and the AM43 interim vote floor (v1.3 scope)

Standard: n42-rs `docs/MIXED_PRODUCTION_STANDARD.md` (main ccf697820). Scope frozen for v1.3 by the
owner: E7a (part 1), the AM42 entry, the AM43 interim rule, and the AM42 item-5 regression test.

## Deferred to v1.4 (not implemented)

- AM42 item 2: the periodic Timeout re-broadcast at least once per base timeout while backing off.
  A tick was drafted and removed; the existing behaviour is unchanged (the Timeout is re-sent when
  the backed-off view timer fires; `h2_rebroadcast_suppressed` untouched). Note for v1.4: the local
  H2 duplicate filter (`H2_REBROADCAST_MIN_INTERVAL` = 750 ms) is below any base timeout, but
  gossipsub and peers' seen-caches drop byte-identical repeats, so a base-rate tick only helps once
  the AM42 req/resp transport exists.
- The `/rpc/consensus_msg/1/ssz_snappy` req/resp transport.
- AM43 W0 from the nonce-signed status extension (vector V14). `TODO(AM43 W0)` in
  `protocol/vote_floor.rs` and `bin/n42-node/src/main.rs` point to it. A gossip-based W0 collector was
  drafted and dropped on the standard owners' instruction: signed gossip reports can be replayed, and a
  Timeout's signature does not cover its HighQC.

## AM42 (rejoin view sync), Profile 1 only

- **Catch-up suspends votes.** The orchestrator's catch-up predicate is `range_catchup.is_active() ||
  h2_v4_catchup_active`; while it holds, `ConsensusEngine::set_catching_up(true)` makes both vote
  guards refuse (R1 and R2). Timeouts still go out, the lock still moves. `sync_in_flight` is left
  out on purpose: a request can outlive its gap, and a caught-up node would lose votes.
- **Entry (item 1), in order** (`ConsensusEngine::enter_live`, `protocol/rejoin.rs`):
  (a) the view timer is reset to the base timeout (`pacemaker.reset_for_view(view, 0)`; the back-off
  counter `c` is kept for later views); (b) the pending or standing proposal for the view is
  re-evaluated under the vote rules and E7a, and voted if allowed (a held PrepareQC for the view is
  retried too); (c) only if no vote was cast, Timeout(v) is sent at once. Outcomes: `Voted`,
  `AwaitingProposal` (block still executing; its import releases the vote, no Timeout), `LeaderBuilds`
  (its proposal carries the self-vote), `TimedOut`, `Silent` (not an active validator).
- **When the entry runs.** On leaving catch-up when the episode lasted ≥ 1 s or the view moved; a
  shorter episode (one parent fetched behind its child) only re-evaluates the standing proposal
  (`revisit_standing_proposal`). At start with a stored view (proposal floor > 0), once a quorum of
  peers is connected, once.
- **The announced Timeout** (`announce_timeout`) does not count toward `c` and does not re-arm the
  timer (the timer did not expire). It is journalled first (E7a).
- **Item 4, leader behind.** A leader that cannot seal at its own view (`leader_disabled` site in
  `execution_bridge.rs`) or is still in catch-up ≥ 1 s at its own view times out at once, once per
  view.
- **Item 5 (already met).** `give_up_view` emits this node's Timeout before processing it; when that
  Timeout completes the TC, the view moves afterwards, so Timeout(old view) is still published.
  Regression test added.

## AM43 interim rule

- A validator whose journal is absent votes only when `N42_CONSENSUS_VOTE_FLOOR=<view>` is set. The
  floor is then the knob, raised by any floor an existing journal holds, never lowered.
- Without the knob it abstains: Timeouts only, no R1, no CommitVote, no proposal. It logs exactly
  `journal missing, no floor source, abstaining` (shared with rs) at start, then at most once a minute
  when it would have voted, proposed or timed out.
- No proposal at or below the floor (`on_block_ready`).
- The floor (or the abstain marker `VOTE_FLOOR_UNKNOWN` = `u64::MAX`) is written and fsync'd with the
  first journal write at start, before anything is signed. A restart that reads the marker abstains
  again unless the knob is set then.
- "Absent journal": no vote log, an empty file, or the all-zero file this client creates, and no
  durable lock. A snapshot (`consensus_state.json`) alone does not count as a journal.
- A partial or unreadable store refuses the start: a vote log of an invalid length, a damaged
  `locked_qc.bin`, or a lock without any vote record (`classify_journal`).
- Gated on Profile-1 validators in a set with other members. Other lines and single-node sets keep
  their old start. Harnesses that start Profile-1 nodes from scratch must pass
  `N42_CONSENSUS_VOTE_FLOOR=0` (fresh keys) or golden + 2 (CU1), or the nodes never vote.

## Shared vote guard

`RoundState::vote_permitted` (`round.rs:177`) = not in catch-up, not abstaining, `view > vote_floor`,
not timed out in `view` (E7a). `may_vote_in` (R1, `round.rs:189`) and `may_commit_vote_in` (R2,
`round.rs:206`) both go through it, so every vote site from part 1 is covered. Proposal refusal:
`proposal.rs:159` (abstaining or at/below the floor) and `proposal.rs:171` (E7a).

## Persistence format

`vote_log.bin` grows to 32 bytes: R1 @0, R2 @8, timeout @16 (E7a), vote floor @24 (AM43). 8-, 16- and
24-byte files load with the missing fields 0 and are extended on open. Other lengths refuse the start.
Abort point for the floor record: `vote_floor_persisted`. Downgrade: older binaries refuse a 32-byte
file; truncate to 24 bytes (drops the floor; a node that was abstaining would then vote on the old
binary's rules).

## Tests

`n42-consensus` (`protocol::state_machine::tests`):
`am42_entry_votes_on_the_standing_proposal_and_sends_no_timeout` (a/b/c order),
`am42_entry_without_a_vote_times_out_at_once`, `am42_entry_waits_for_an_executing_standing_proposal`,
`am42_entry_of_a_leader_that_builds_sends_no_timeout`, `am42_no_votes_during_catchup_but_timeouts_go_out`,
`am42_leader_behind_times_out_at_once`, `am42_own_timeout_that_completes_a_tc_is_still_published`
(item 5), `am43_abstaining_node_never_votes_or_proposes_but_times_out`,
`am43_operator_floor_votes_only_above_it`, `am43_vote_floor_is_never_lowered`.

`n42-consensus-service`: `orchestrator::tests::am42_rejoin::{am42_catchup_suspends_votes_and_its_end_runs_the_entry,
am42_short_missing_parent_episode_only_revisits_the_proposal,
am42_start_with_a_stored_view_announces_once_a_quorum_is_connected,
am42_leader_that_cannot_build_times_out_at_once, am42_leader_behind_in_catchup_times_out_at_once}`;
`orchestrator::tests::am43_vote_floor::{am43_floor_is_persisted_on_first_write_and_survives_a_restart,
am43_operator_floor_on_a_missing_journal_votes_above_it,
am43_knob_below_the_journal_floor_leaves_the_journal_floor}`; `persistence::tests::{am43_plan_vote_floor_interim_rule,
am43_classify_journal_refuses_damaged_or_partial_stores,
am43_vote_floor_field_round_trips_and_older_files_load_without_it}`.

Vote sites behind these guards: R1 `send_vote` `proposal.rs:633` (reached from the optimistic,
import-gated `proposal.rs:721` and deferred-check `proposal.rs:793` paths and from the AM42 entry
`rejoin.rs:113`), R1 leader self-vote `proposal.rs:264`, R2 follower `proposal.rs:571`, R2 leader
self-vote `voting.rs:238`.

Results: `cargo test -p n42-consensus -p n42-consensus-service --lib` passes (324; 420 + 7 ignored);
`--test integration_test` 67; `profile1_v6` 20; clippy `-D warnings` on both crates clean;
`cargo check -p n42-node-bin` clean. The intermediate AM42 commit alone passes lib tests (321; 414)
and clippy.

## Commits

- `9bcd892` E7a (part 1).
- `2b7b1ef` AM42 entry, leader behind, item-5 test.
- AM43 interim rule, 32-byte vote log, start refusal on a damaged store, this devlog part.

## Open points

- AM43 (ii) (W0 only from direct replies after start) cannot be met before the req/resp transport; the
  operator floor is the supported path.
- v1.4: re-broadcast tick, req/resp transport, nonce status extension (W0 + 2).
