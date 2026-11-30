# devlog-217: eager import keyed by block hash (fork sibling after a timeout)

Date: 2026-11-30. Branch `fix/eager-import-fork-sibling` (ef7b0fc), on top of `int/c-leg-fixes` (#86).

## Problem

Profile 1 mixed round mxc3, leg J-n26. In views 92-94, ~150 s passed with no commit on any client.

- View 91 timed out (silent leader rs 1). TC(91) formed at 08:28:18.088 UTC.
- rs 1's view-91 block (height 85) reached members 3 and 4 at 08:28:18.105, after the TC, when the proxy healed. Both members eagerly imported it with `new_payload(Valid)`. That raised the eager-import watermark to 85.
- View 92's proposal was a different block at the same height 85. Both members logged
  `follower eager import: skipping already validated block number` and never sent it to reth.
- In H2 participant mode the commit vote waits for that eager import, so it stayed held and view 92 timed out.
- In views 93 and 94, the leaders (members 3, then 4) built on the locked parent, i.e. view 92's block. Every build FCU returned no payload id ("reth may be syncing"), because reth never had that block. Both views timed out.
- View 95 (gov5 0) recovered the chain.

The cause is the guard in `execution_bridge.rs`: an `AtomicU64` that holds the highest eager-validated block number (`fetch_max`). Any block at or below that number was skipped, whatever its hash.

The view-change handler reset the watermark to 0 to allow a re-proposal at the same height. That reset raced the late block of the timed-out view: the reset ran at the view change, and the late block's import set the watermark again 17 ms later. The guard dates from 91c92df (2026-07-22). It is not part of the C-leg fixes.

## Fix

- **`EagerImportGuard`** replaces the number watermark. It remembers the last 256 block hashes that got `new_payload(Valid)` from the follower eager import, the leader eager import, or the Gov5 leader pre-proposal validation. Only those exact hashes are skipped. A fork sibling at a validated height is a different hash and is imported. The view-change reset is removed.
- **Build-parent re-import.** If the build FCU returns no payload id, the node holds the parent's block data (`pending_block_data` or `committed_blocks`), and no eager import of it is running, `reimport_build_parent` imports the parent through the background import. That import's completion re-arms the leader build in the same view. The log line is `build parent unknown to the execution layer; importing its retained data`, and the metric is `n42_build_parent_reimport_total`.

Alternatives considered:

- **Keep the number watermark and reset it later** (at TC formation, or at a re-proposal). Rejected: any reset point can still race a late block, and the watermark also hid siblings below the head.
- **Remove the guard.** Rejected: duplicate block data (direct push plus gossip) would execute the same block twice. `pending_block_data` already drops exact duplicates before this point, but the leader path and the Gov5 validation path rely on the guard.

## Tests

- In `execution_bridge` (unit tests):
  - a fork sibling at a validated height is not skipped;
  - a Syncing out-of-order child does not hide its missing parents;
  - only `Valid` marks a hash;
  - the oldest hashes are evicted beyond the capacity.
- In the orchestrator: `a_late_block_does_not_hide_the_re_proposal_at_its_height`.
  - Late block A at height 85 is validated; re-proposal B at 85 then reaches `new_payload` and its eager completion, and becomes the finalized FCU head on commit.
  - A delivered again is not executed a second time.
  - The test does not drive a full H2 vote round; vote release on eager completion is covered by existing tests.
- `n42-consensus-service`: 455 tests pass. `cargo clippy -D warnings` is clean.

## Mixed-round result (mxc4b, build ef7b0fc, sha256 34a2f723…fb4d)

- J-n26 reproduced the mxc3 trigger:
  - TC(71) formed at 09:29:06.088 UTC;
  - rs 1's late view-71 block was imported at 09:29:06.106;
  - view 72's re-proposal at the same height was imported at 09:29:12.031 and committed at 09:29:12.040, 5.95 s into the view.
- J-n26 and J-rs: PASS.
- On members 3 and 4:
  - 0 skipped blocks;
  - 0 `build parent unknown`;
  - 0 `did not return payload_id`;
  - ERROR and panic 0.

## Related finding: the adaptive pacemaker base

mxc3 J-gov5 showed a 36 s timer with c = 0. `Pacemaker::effective_base_timeout` is `max(base, 2 × p95)` over the last 20 commit latencies. With 20 samples, p95 is the maximum. There is no time decay. The 18 s commit of J-n26's held anchor view (view 90) therefore set member 4's base to 36 s for the next 20 commits. Member 3's 32 s commit gave it 64 s.

The mixed rounds now space J legs at least 21 commits apart. Whether the window should decay is open, and is a protocol question for the three clients.

## Status

- [x] Hash-keyed eager import guard; view-change reset removed
- [x] Build-parent re-import on FCU without a payload id
- [x] Unit and orchestrator tests
- [x] mxc4b J-n26 / J-rs PASS on the fix build
- [ ] J-gov5 and the final header check of mxc4b
- [ ] PR and merge together with #86 (owner's go)
