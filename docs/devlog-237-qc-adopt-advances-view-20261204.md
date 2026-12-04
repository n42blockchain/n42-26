# devlog-237: adopting a verified QC advances the view; Status-triggered range catch-up (2026-12-04)

Branch `fix/qc-adopt-advances-view` from `origin/main` (0fd38f60). Found while preparing the
chain-94 cutover rehearsal mxcp1 (n = 4); the rule is the coordinator's cross-client standard,
n42-rs implements it on a branch of the same name.

## 1. Problem

- A Profile-1 node started from a CP1 bundle (`n42-init-snapshot --bundle`) has no
  `consensus_state.json` and no journal, so `main.rs` takes the fresh path: `RoundState::new`,
  view 1, genesis lock.
- Range catch-up (`bodies_by_range/2` + `commit_qc/1`) imports blocks but moved neither the
  view nor the lock.
- The view therefore moved only when a peer above sent a message carrying a verifying QC (the
  QC jump in `process_message_inner`), or by TCs, one tenure (8 views) each. A fleet in which
  every member starts from the bundle never reaches its vote floor (e.g. 14,701,384): a
  cold-start stall.
- Coordinator's second finding (log `/data/n42-build/cp1-catchup-0fd38f6/home/node.log`): a
  keyless P1 follower started at 14,700,568, connected only to a silent gov5 source at
  14,700,662, never caught up. The Status handshake completed (no `gov5 status outbound
  exchange failed` line within the 10 s request timeout; the success line was at debug level),
  `Gov5PeerStatus` reached `note_range_peer_status`, but that only recorded the height: the
  range client activated only from the missing-parent branch of a gossiped block, and with
  nothing staged its goal was the head itself. A silent source gossips nothing.

## 2. Rule (cross-client)

Adopting a verified QC, pulled or fetched (a `commit_qc/1` answer during range catch-up, the
CP1 bundle's anchor QC at start), moves the view to `qc.view + 1` through the existing QC-jump
path and raises the lock. It is journalled as the jump always is. The vote floor is kept (no
vote at or below it, never lowered). No client depends on a peer advancing first.

## 3. Design and implementation

### Engine: `ConsensusEngine::adopt_verified_qc` (`n42-consensus/src/protocol/qc_adopt.rs`)

- Verifies the QC again with the check a message-carried QC gets
  (`verify_qc_any_domain_or_known`: either domain, the QC's own epoch set); the caller's earlier
  check is not trusted alone.
- `qc.view >= current_view`: `note_verified_qc` + `jump_to_verified_qc` (the same function the
  far-future message path ends in): lock, `SyncRequired`, `advance_to_view(qc.view + 1)`,
  `ViewChanged`. Returns `QcAdoption::Jumped`.
- Below the view: `adopt_qc_if_higher` (AM38 item 1 lock). Genesis QC ignored. Forged:
  `QcAdoption::Unverified`, nothing changes.
- Journal: the jump signs nothing. The new lock is offered as the v1.4 entry certificate by
  `ensure_view_entry_durable` before the first signature in the new view (the unit test
  checks `entry:qc:40` precedes `timeout:41`), and the orchestrator snapshots on `ViewChanged`
  (`persist_view_change`). Floors (vote floor, timeout floor, vote clocks) are not touched;
  `last_committed_qc` is not touched.
- `adopt_view_report_qc` (V14-1) is left as is.

### (b) Fetched commit QC (`orchestrator/range_sync.rs`)

- `handle_commit_qc_reply`: after `verify_commit_qc_reply` (strict: commit domain, the QC's own
  epoch set, header chain down to the request) the anchor's QC goes to
  `adopt_fetched_commit_qc`, which converts it (`quorum_certificate_from_h2`) and calls
  `adopt_verified_qc`. This runs whether or not the range client is active, so a node that
  restarts behind also moves up.

### (a) CP1 anchor QC at start

- Our init did not keep the QC: `cp1-anchor.json` recorded only `anchor_qc_view`,
  `anchor_block_*` and `q`, and `commit-qc.bin` stays in the bundle. Chosen: store it at init
  (no new runtime flag). `VerifiedAnchor` keeps the verified QC; `cp1-anchor.json` gains an
  optional `anchor_qc` (SSZ-encoded H2 QC, hex). Records written before stay readable.
- `Cp1Anchor::anchor_quorum_certificate` decodes it and checks it names the recorded view and
  block.
- `main.rs`: only when Profile 1, no snapshot and `JournalState::Missing` (any journal wins:
  nothing is seeded). An unreadable QC logs a warning and the node starts as before.
- The QC is handed to the orchestrator (`with_cp1_anchor_qc`), because the engine's H2-v4
  signing profile is set by `with_h2_v4_participant`, after the engine is built.
  `ConsensusService::run` calls `adopt_cp1_anchor_qc` first: it re-verifies the QC as the init
  did (H2-v4, Commit domain over the zero changes hash, the Profile-1 genesis set) and then
  `adopt_verified_qc`. Any failure logs an error line and the node starts exactly as today
  (view 1, genesis lock).
- Start view is `anchor_qc_view + 1` (= `q + 1` when the anchor QC is the highest certificate
  of the bundle; `q` may be higher through an embedded header QC). CP1's floor rule (`q + 2`)
  is unchanged.

### Status-triggered range catch-up (`range_catchup.rs`, `range_sync.rs`)

- `note_range_peer_status` now calls `consider_status_catchup`, which starts a run through
  `RangeCatchup::activate_from_status` when the client is idle, no background import is
  queued, the anchor mode is `enforce` (Profile 1), and the status height is a real gap
  (`activate_gap < gap <= max_window`).
- The height is a hint only. Nothing is executed without a strict anchor (a verified
  commit-domain header QC, the engine's committed QC, or a verified `commit_qc/1` answer), as
  in every enforce run; the header gate and execution still run on every import.
- `status_height(k)`: the (f+1)-th highest height of the peers whose hint still counts
  (connected, not excluded, fewer than `STATUS_HINT_ATTEMPTS` = 3 soft failures since their last
  useful reply, fewer than 3 unanswered `commit_qc/1` requests in the run); the highest when
  fewer than f+1 such peers reported (one source).
- With nothing staged, a status-driven poll's goal is that height (recomputed every poll), with
  no slack; a peer that keeps failing drops out and the run ends caught up instead of waiting.
- A status-driven run fetches upward from the head (the top is a peer's claim, not an anchor):
  each reply anchors itself through its header QCs, the last block through `commit_qc/1`.
- `note_commit_qc_failed` (refused, failed, or a reply that fails verification), status-driven
  runs only: the peer backs off, counts a `commit_qc/1` failure, and the unanchored bodies it
  served are dropped and fetched again; after 3 it is asked neither for bodies nor for anchors
  in the run (until its next Status). Runs below a staged block keep today's behaviour (a
  trailing server certifies its tail later).
- A status-driven stall sets no cooldown, so it never holds back a run a gossiped block would
  start.
- At most one status-driven run per `STATUS_RUN_COOLDOWN` (30 s); each starts every peer's
  soft-failure count afresh (excluded peers stay excluded), and its `commit_qc/1` failure counts
  are cleared when it ends, so a later block-driven run never inherits them.
- `n42-network`: the validated Status response is logged at info (it was debug, which is why
  the follower's log showed nothing after `queued gov5 Status handshake`).

## 4. Tests

- `n42-consensus` unit (`protocol::qc_adopt::tests`):
  `adopted_qc_above_the_view_jumps_locks_and_journals`,
  `adopted_qc_not_above_the_view_or_forged_does_not_jump`.
- `n42-consensus` integration `tests/qc_adopt_cold_start.rs` (4 engines, tenure 8 with
  rotate-on-timeout, everyone at view 1 with the genesis lock, the chain's commit QC at
  V = 1000, floor F = 1030, at most 40 timeout rounds):
  `cold_start_fleet_adopts_the_chain_qc_and_commits_above_the_floor` (all reach V + 1, then
  above F, commit a block above F, nothing at or below F) and
  `cold_start_fleet_without_adoption_stalls_below_the_floor` (no commit, every view below V,
  the lock never moves).
- `n42-consensus-service` orchestrator (`orchestrator::tests::qc_adopt`):
  `cp1_anchor_qc_seeds_the_view_and_lock_at_start`, `a_bad_cp1_anchor_qc_starts_as_today`
  (Vote-domain, forged, non-H2-v4), `a_fetched_commit_qc_advances_the_view`,
  `a_higher_status_head_starts_range_catchup` (568 -> 662 as in the follower's log; below the
  threshold and in observe mode nothing starts).
- `n42-consensus-service` range client (`range_catchup::tests::status_driven`):
  `an_honest_status_head_triggers_catch_up_to_it`,
  `a_lying_status_peer_costs_bounded_attempts_and_never_the_head` (liar refuses, is silent,
  forges QC-less blocks, forges bad QCs; claims the honest head with k = 2, or 1,000,000 with
  k = 1; the head is always the honest head, at most 6 range and 3 `commit_qc/1` requests to
  the liar), `a_lone_lying_status_peer_moves_nothing_and_holds_nothing`,
  `status_hints_start_runs_only_in_enforce_and_on_a_real_gap`,
  `status_height_ignores_one_peers_claim_and_failing_peers`,
  `commit_qc_failures_are_per_status_run_and_runs_are_spaced`.
- `n42-init-snapshot` `cp1_init_writes_a_datadir_the_node_starts_from`: the record carries the
  anchor QC, it decodes to the recorded view and block, a mismatched record is refused.
- `cargo clippy --all-targets -- -D warnings` clean; `cargo test -p n42-consensus
  -p n42-consensus-service -p n42-network` and the `n42-init-snapshot` tests pass.

## 5. Review round (subagent review of 0509ef1)

No safety finding. Liveness findings fixed:
- `commit_qc_failures` outlived the run and could exclude honest peers from a later
  block-driven run: cleared in `deactivate`; a new Status no longer resets it mid-run.
- A liar could renew its attempts by reconnecting, and a `NotAnchor` answer cost it nothing:
  the 30 s status-run cooldown, and `NotAnchor` now counts as an unanswered request.
- `note_commit_qc_failed` acted after a block was staged: it now acts only with nothing staged.
- `consider_status_catchup` now also defers to the reverse walk (`h2_v4_catchup_active`,
  staged blocks).
- Tests: the status-driven runs assert `Deactivation::CaughtUp`; the cold-start test asserts
  no Round-1 or commit vote at or below the floor; a vacuous assertion was removed; new
  `commit_qc_failures_are_per_status_run_and_runs_are_spaced`.
- Known limit: a status-driven run puts the node in catch-up (votes suspended) while it runs. A
  validator with at least f+1 credible peers in sync never starts one on a single false claim
  (the (f+1)-th height is not a gap); with fewer peers a false claim costs at most one run
  (bounded by the stall timeout) per 30 s.

## 6. Review round: binding the CP1 anchor QC to the node's snapshot

Coordinator review of the (a) path: a verified Commit QC of the genesis set proves that the
chain committed *some* block, not that this node holds the chain below it. The start now seeds
only from a QC bound to the snapshot this node holds.

Design:
- `Cp1Anchor::read_bound_anchor_qc` (`bin/n42-node/src/cp1_anchor.rs`) replaces the plain read
  in `main.rs`. It returns `Ok(Some(qc))` only when all of these hold: the record is at most
  `CP1_ANCHOR_SEED_MAX_BYTES` (256 KiB; checked by `metadata` before reading, and the read is
  `take`-bounded against growth), parses with the expected format; its chain id and genesis are
  the node's (as `open_cp1_qmdb_store` checks); its (P, hash(P), post-state root) equals the
  node's QMDB execution base (`qmdb_execution_base`, which `open_cp1_qmdb_store` already matched
  against the base file header); hash(P) is the node's canonical block P (reth `block_hash`);
  the anchor block links to that head; the QC decodes and names the recorded block and view.
- Linkage: if the node's canonical chain holds the anchor block's number, the block there must
  be the anchor block. Otherwise the anchor block must be P+1 and equal `next_block_hash`, the
  child of P the init verified (`next.parent_hash == hash(P)`) against the canonical P checked
  above. The node does not keep the bundle's headers between P+1 and a later anchor block, so
  an anchor block beyond P+1 that the node does not hold yet is not bound and not adopted.
- `Ok(None)`: no record (not found) or a record without the QC. `Err(reason)`: the start logs
  `CP1 anchor QC not adopted; starting without it` and starts as before. The seeding never
  refuses a start.
- `anchor_qc` is now kept as raw JSON (`Option<serde_json::Value>`, a `0x` hex string when
  well formed). A malformed value no longer fails `Cp1Anchor::read`, so it cannot turn into a
  refused start through the QMDB-base or JSON-RPC-bounds reads. Those reads and their refusals
  (mismatched chain, genesis, QMDB base) are unchanged.
- The engine still re-verifies the QC (Commit domain, zero changes hash, genesis set) in the
  orchestrator before it jumps.

Tests (`bin/n42-node/src/init_snapshot_tests.rs`, `n42-init-snapshot` tests 30/30):
- `the_cp1_anchor_qc_seeds_only_when_bound_to_the_node_snapshot`: adopted at P and past P with
  the anchor block canonical; refused for another chain id, another genesis, another QMDB base,
  another canonical P, and another block at P+1.
- `a_validly_signed_anchor_qc_on_an_unlinked_block_is_not_adopted`: a bundle whose validly
  signed QC names P+2 is not adopted by a node at P or P+1, and is once the node holds P+2;
  another bundle's record (pivot 5) copied into the data directory is refused.
- `an_oversized_or_corrupt_cp1_anchor_record_skips_the_seeding`: bad hex, a non-string value
  and a truncated QC leave `Cp1Anchor::read` working and only skip the seeding; a record without
  the QC seeds nothing; a record above the bound and unparsable JSON are skipped; no record is
  `Ok(None)`.
- Orchestrator side unchanged: a skipped seed is `with_cp1_anchor_qc` not called, the start of
  `a_bad_cp1_anchor_qc_starts_as_today`.

## 7. Status and follow-ups

- Done: engine entry, (a) and (b), Status-triggered catch-up, anchor binding, tests, devlog.
- Not done: binding an anchor block beyond P+1 at P (would need the bundle's headers P+1..anchor
  kept in the data directory).
- Not done: a periodic Status re-probe (Status is exchanged on connect only; a node that falls
  behind a silent peer while connected learns of it at the next connect or a gossiped block).
- Not done: adopting the highest verified header QC of a range import as a jump (the rule names
  `commit_qc/1` answers; the tail of every status-driven run takes one).
- The `anchor_qc` field is n42-26's record only; n42-rs passes the bundle directory instead.
