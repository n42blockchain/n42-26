# devlog-232: the Profile-1 header gate on every intake path (2026-12-03)

Branch `fix/p1-intake-header-gate`, based on origin/main `2d323a1`.

## Problem

A review found three ways an external block reaches a Profile-1 node without
the header gate the orchestrator's import path applies
(`validate_profile1_header`: B1-B4, B8-B10, B13, B14, A23, plus the B10 slot
rule and the B6 rewards rule in `N42Consensus`):

1. the authenticated Engine API (`newPayload`, and `forkchoiceUpdated` to an
   unknown head, which makes the engine download the block);
2. reth's devp2p sync (pipeline / backfill header and body downloaders);
3. the CLI commands `import`, `import-era` and `stage`.

What was already in place: `N42Consensus` checked B10 (`check_profile1_slot`)
in `validate_header` / `validate_header_against_parent` /
`validate_body_against_header` / `validate_block_pre_execution`, and B6
(`check_profile1_rewards`) in the two body hooks, on every reth path. #101 made
`convert_payload_to_block` bind a payload only to a 24-element Profile-1 header
(`bind_profile1_header`). Missing on reth's paths: everything else in
`validate_profile1_header`: the seal (B2), the proposer (B3), the embedded
CommitQC (B1), the zero fields (B3), the slot grid (B4), requestsHash (B8),
blob gas (B9), gasUsed (B13), the base fee (B14), the gas limit (A23) and the
view above the parent's.

## Design

### One hook for every reth path

reth calls `HeaderValidator::validate_header_against_parent` on every path
that brings a block in:

- `spawn_convert_and_validate` in the engine tree (payload_validator.rs), for
  both `BlockOrPayload::Payload` (newPayload) and `BlockOrPayload::Block`
  (blocks the engine downloads after a forkchoice update, backfill blocks);
- the devp2p header downloaders (`reverse_headers.rs`, `headers/downloader.rs`
  `validate_header_with_parent`);
- the file client (`file_client.rs`, `import`).

So the gate goes there, once, in `N42Consensus` (no reth change). The header
rules live in `n42-consensus-service`, which depends on `n42-consensus`, so the
adapter takes them through a trait object:

- `n42_consensus::Profile1HeaderCheck` (adapter.rs): `check_header_against_parent(header, hash, parent, parent_hash)`.
- `N42Consensus::with_profile1_header_gate`, and `check_profile1_header` run
  from `validate_header_against_parent` right after the B10 slot check.
- **Fail closed:** on a Profile-1 chain a consensus without an installed gate
  refuses every header ("no Profile-1 header gate is installed"), so a future
  construction path that forgets it cannot import unchecked blocks. Other
  chains never consult the gate.

The implementation is `n42_consensus_service::profile1_reth_gate::Profile1ConsensusGate`
(new file). It is installed by `N42ConsensusBuilder::build_consensus`
(components.rs) through `n42_node::profile1_header_gate(genesis)`, which
returns `Some` only for a Profile-1 genesis and fails node start if the gate
cannot be built.

### What the reth gate checks

- **Binding (B10-B12).** reth's stored header lacks element 24
  (`mobileRegistryRoot`). The gate completes it from the remembered native
  header or zero, the same rule `bind_profile1_header` uses at newPayload, and
  requires the 24-element encoding to hash to the hash reth holds the block
  under. A block reth sealed under its Ethereum header hash (devp2p, the file
  client) is no Profile-1 block and is refused here.
- **The header rules**, by `validate_profile1_header_on_link`, a split of
  `validate_profile1_header` that takes the parent's link fields
  (`Profile1ParentLink`) and view instead of its full 24-element header: reth
  holds the parent under its authenticated hash, but not its encoding. The
  original function now delegates to it; no rule is duplicated.
- **B1 ancestry** is walked with `b1_ancestry_by` (a `(number, parentHash)`
  lookup form of `b1_ancestry`, which now delegates to it) over the parent,
  genesis and the native-header registry. An **undecided** walk (a header this
  node does not hold) does not refuse the QC: reth caches a consensus refusal
  as an invalid block, and a gap in local history is not a contradiction. The
  QC is still verified as a commit-domain quorum of the genesis set, and a
  positive contradiction is still refused. Counted as
  `n42_profile1_reth_gate_ancestry_undecided_total`. The orchestrator's gate
  keeps its retryable `AncestryUnknown`.
- **No clock.** Like catch-up and journal replay this is import, not a live
  acceptance point; B4's live bound stays with the orchestrator.
- Refusals are logged and counted by `log_profile1_refusal` with path
  `reth_consensus`.

Alternatives considered: a separate check in the engine validator
(`convert_payload_to_block`) covers newPayload only, not downloads or devp2p;
putting the rules into `n42-consensus` would need `n42-network` (QC decode,
H2-v4 identity) and the anchor verifier there, inverting the crate graph; a
process-global hook would work but hides the dependency, where the builder
argument keeps it explicit.

### The CLI: refuse

`cli.run` runs every reth subcommand except `node` with reth's Ethereum
components (`EthBeaconConsensus`, the Ethereum EVM), so `N42Consensus` and its
gate never see what those commands import. Their readers also seal headers
under the Ethereum hash, which is never a Profile-1 block hash, so they cannot
import a Profile-1 chain correctly in any case. Rewiring them to N42's
components would be a larger change for commands no Profile-1 runbook uses.
So, on a Profile-1 genesis, `bin/n42-node/src/p1_cli_intake.rs` refuses before
anything opens the datadir:

- `import`, `import-era` (the reviewed paths),
- `stage run`, `stage dump` (run stages over devp2p downloads or with the
  Ethereum EVM),
- `init-state` and `download` (also bring state, or a header, or a whole
  datadir in without the gate; noticed while tracing).

`stage drop` and `stage unwind` only remove data and stay available for
recovery; read-only commands and `node` are unaffected. Non-Profile-1 chains
run every command as before.

## What each path does now

| Path | Now |
|------|-----|
| newPayload | `convert_payload_to_block` binds the 24-element header (#101); `validate_header_against_parent` runs B10 + the full header gate; `validate_block_pre_execution` runs C1-C4 + B10 + B6 |
| forkchoiceUpdated to an unknown head | the downloaded block goes through the same `spawn_convert_and_validate`: gate; under its Ethereum hash it is refused by the binding check |
| devp2p pipeline / backfill | the header downloaders call `validate_header_against_parent`: gate (and binding refusal for Ethereum-hashed headers); body downloads run B6 / B10 as before |
| `import`, `import-era`, `stage run/dump`, `init-state`, `download` | refused on a Profile-1 chain |

## Tests

- `n42-consensus` adapter: `profile1_header_gate_runs_on_profile1_chains_only`
  (no gate on a P1 chain refuses; an installed gate's verdict is the hook's;
  on non-P1 chains, Ethereum and Gov5H2 profiles, a refusing gate changes
  nothing).
- `n42-consensus-service` `profile1_reth_gate::tests`:
  `v1_blocks_pass_the_reth_gate`,
  `every_v1_import_refusal_is_refused_by_the_reth_gate` (every decodable V1
  import refusal vector),
  `slot_number_and_header_field_refusals` (B10, B3 difficulty, A23 gas limit,
  resealed by the leader), `a_header_under_its_ethereum_hash_is_refused`,
  `no_gate_for_other_chains`.
- `n42-node` `tests/profile1_import.rs`:
  `profile1_header_gate_runs_on_every_reth_intake_path`: a block built,
  executed and sealed by the wrong validator (B2) is refused by newPayload, by
  the engine's block path under its Profile-1 hash and by
  `validate_header_against_parent`; the valid block passes all three and its
  Ethereum-hashed copy is refused on the block path and the hook.
- `bin/n42-node` `p1_cli_intake::tests`:
  `profile1_chain_refuses_ungated_intake_commands`,
  `other_chains_run_every_command`.
- The existing Profile-1 engine tests (`profile1_import.rs`,
  `profile1_deferred.rs`) now install the gate; `profile1_import_vectors.rs`
  installs it on the same terms as its orchestrator-gate check
  (`gate_verdict`): the vector's proposer as the validator set and B2 let
  through, because the includability vectors carry a zero seal and a
  synthetic proposer. Found when `block_size_at_import_is_the_wire_length`
  failed on B3 with the node's own validator set; `P1_IMPORT_ALL=1` passes.

## Status

- [x] Engine API newPayload / FCU downloads: gate
- [x] devp2p sync: gate in N42's consensus hook, no reth change
- [x] CLI intake commands: refused on Profile 1
- [x] Tests per path, non-P1 unchanged

## Follow-ups

- Every engine-path block of a Profile-1 node now verifies the seal and the
  embedded QC twice (orchestrator gate and reth gate). This was measured
  below at ~1.5 ms per block, within noise of main. If it ever shows in
  profiles, the parked skip-cache draft would let the reth gate skip headers
  the orchestrator gate admitted.
- The reth gate's B1 ancestry is lenient when undecided; a provider-backed
  header lookup would decide more walks after a restart.
- devp2p cannot carry a Profile-1 chain (the eth wire header is not the
  24-element header and is hashed differently). If peer sync over reth's
  network is ever wanted, it needs a Profile-1 header type in reth's
  primitives: a reth-level change, out of scope here.

## Cost of the second seal/QC check (2026-12-03)

The reth gate repeats on every engine-path block the seal and QC
verification the orchestrator gate already did. This section measures what
that costs.

**Method.** The devlog-227 latency method, one arm per binary:

- A fresh 4-validator Profile-1 devnet: chain 42917, 1 s blocks, base timeout
  4 s, tenure 1.
- Load: `n42-stress --target-tps 1000 --duration 300 --accounts 2000
  --batch-size 100 --concurrency 64` over the four RPCs. This gave 1,196
  tx/block over 302 blocks in both arms, with no RPC errors.
- Logging: `RUST_LOG` with `n42::profile1=debug,n42::cl::engine=debug`, and
  `N42_CONSENSUS_VOTE_FLOOR=1`.
- Follower votes over views 40-330, 873 per arm.
- Nodes on CPUs 64-98,100-111 and stress on 112-127. Release binaries built
  the same way (`taskset -c 128-191`).
- The two arms:
  - main 2d323a1
  - the branch at ec0b26e, which is 2572216 plus timing only: a
    `n42_profile1_reth_gate_ms` histogram and a debug line on target
    `n42::profile1::reth_gate`

Scripts and logs are in `/data/n42-build/p1gate-perf/` (`run.sh`,
`analyze.py`, `main/`, `branch/`).

| ms (p50 / p90 / p99) | main 2d323a1 | branch ec0b26e |
|---|---|---|
| reth gate per check (debug lines, all nodes) | - | 1.43 / 1.77 / 2.93 (n = 1,373, max 4.26) |
| reth gate, `n42_profile1_reth_gate_ms` node0 | - | 1.50 / 1.79 / 1.95 (count 343) |
| Checked -> Round-1 vote sent | 7.22 / 10.75 / 41.35 | 7.46 / 10.52 / 13.02 |
| proposal received -> Round-1 vote sent | 17.63 / 22.16 / 53.75 | 17.57 / 20.82 / 24.26 |
| proposal received -> Committed (followers) | 30.12 / 36.67 / 146.39 | 30.34 / 33.64 / 37.95 |
| view length (voted views) | 1000.57 / 1008.23 / 1181.64 | 1000.18 / 1006.09 / 1014.31 |

**What the numbers show.**

- The gate runs once per block per node (343 checks on a node for 343
  blocks) and costs about 1.5 ms.
- In both arms the Round-1 vote waits for `block_imported`, so the check is
  on the vote path. Even so, the p50 shift is within noise: +0.24 ms
  Checked -> vote and -0.06 ms proposal -> vote.
- Commit latency moves by +0.22 ms at p50.
- The tails differ, but in the branch's favour (main had a few slow views).
  They are run-to-run noise, not an effect of the gate.
- `n42_profile1_reth_gate_ancestry_undecided_total` stayed at zero.

**Decision.** At 1,200 tx/block on 1 s views the double check is not
visible, so the skip-cache stays out of the PR. A draft is kept in
`/data/n42-build/p1gate-perf/skip-cache-draft/` in case larger committees or
slower hosts make the gate show up. It is a process-global, bounded set of
hashes the orchestrator gate admitted; after binding the header to its hash,
the reth gate would skip a hash in that set.

**Problems along the way.** Three earlier main-arm attempts were discarded:

- n42-stress signs for chain 4242 unless `N42_CHAIN_ID` is set. Every send
  was refused and the blocks were empty.
- The launcher recorded wrapper-shell pids instead of the node pids.
- The first port plan (31500-32003) overlapped the mixed round's body ports
  31700-31703 and was stopped on request. The arms reported above ran on
  41500-42003.

## AM37 crash/restart set (2026-12-03)

This is the standard set for a PR that touches block intake, run on the
release binary of ec0b26e: 2572216 plus the timing histogram and debug line
only (sha256 `4becfb242aae57a4...`).

- Harness: `/data/n42-build/am35e2e-f2-n42-26`. The existing scripts were
  copied, not edited: `net-p1g.sh` with BASE 40800, and the `-p1g` copies of
  run/cont/arm15/am37.
- Driver scripts: `tools/p1gateleg.sh`, then `tools/p1gateleg2.sh`.
- Every member ran with `N42_CONSENSUS_VOTE_FLOOR=0` on CPUs 64-98,100-127.
- Tally log: `p1gate.log`.

| case | result |
|---|---|
| arm15: 15 whole-set kills (5 after commit, 5 on the leader's R2, 5 on a follower's R2) | 15/15 pass; fullchain equal and locked != committed in every case |
| AM37 lag 1 (lagging member + whole-set kill under load, txhash) | pass. Laggard head 60 at restart, at head in 3.55 s. 0 refused, 0 stalled, 0 fetch failures. Common height 202, no mismatches. txhash pass |
| F8: 5 kills on the first "commit vote released after durable lock" | 5/5 pass; fullchain equal and locked != committed in every case |

**Problem: the first lag and F8 tries failed in the harness, not in the
node.**

- In both tries node1's RPC server failed to bind 127.0.0.1:40816 with
  EADDRINUSE: once at the lag restart under load, once at the first F8 start.
- Cause: the new port range 40000-49999 lies inside the kernel's ephemeral
  range (32768-60999). A client socket, or its TIME_WAIT, can hold a node
  port. The old BASE 23800 was below that range.
- Fix: `p1gateleg2.sh` reran both cases after waiting until no socket in any
  state used 40800-40823. Both then passed.
- The try-1 logs are kept in `p1g-try1/`.
- Any harness that runs inside the ephemeral range needs this wait, or
  ports reserved with `net.ipv4.ip_local_reserved_ports`.

## Status (perf and AM37)

- [x] Double seal/QC check measured: ~1.5 ms per block, no visible vote or
  commit latency cost; no skip-cache
- [x] AM37 set: arm15 15/15, lag pass, F8 5/5

## Review follow-up: epochs, devp2p, mobileRegistryRoot, the leader's own block (2026-12-03)

The coordinator asked four questions before approving the PR. Each answer
was checked against the code, and two gaps were fixed.

### (a) Validator set across epoch boundaries

- **Answer.** On Profile 1 the genesis set and the leader schedule are the
  same in every epoch.
  - The reth gate (`profile1_reth_gate.rs:52-56`) and the orchestrator
    gate (`profile1_header.rs:825-829`) both build the genesis set.
  - The leader is `(view / tenure) % n` (`profile1_header.rs:516`;
    `leader_index`, `selection.rs:323`). It has no epoch term.
  - `epochLength` (A18) only numbers view ranges. With rotation and a
    tenure above 1, it also clamps the view after a TC (`selection.rs:248`).
    That moves which view comes next, not who leads a view, and neither gate
    checks views beyond "above the parent's".
  - `committeePool` (A19) only feeds the `parentBeaconBlockRoot` evidence
    check.
  - The engine marks Profile-1 membership as fixed (`main.rs:1576`), and an
    unstaged boundary keeps the set (`carry_epoch_forward`). RPC add/remove
    is refused (`state_machine.rs:1080`).
- **Gap found and fixed.**
  - An `epoch_schedule.json` in the datadir staged a set straight into the
    epoch manager, past that refusal (`consensus_loop.rs:379`,
    `orchestrator/mod.rs:4807`).
  - On Profile 1 this would only have made the node refuse its own chain,
    since both gates use the genesis set.
  - A Profile-1 node now refuses to start when that file exists
    (`refuse_profile1_epoch_schedule`, `main.rs:2750`).
- **Tests.**
  - `profile1_reth_gate::tests::a_chain_across_epoch_boundaries_passes_both_gates`:
    a genesis with `epochLength` 3 and the committee pool, chained through
    epochs 0-4. View 8 times out on a boundary. Every block carries a
    commit-domain QC and is sealed by its view's leader. The reth gate and
    `Profile1ImportGate::admit` admit each block. For every view the fixed
    epoch manager names the same set and the same leader.
  - `profile1_epoch_schedule_tests::a_profile1_node_refuses_an_epoch_schedule`.

### (b) Download and backfill

- **Answer.** These paths cannot reach the gate on Profile 1:
  `N42NetworkBuilder` (`crates/n42-node/src/p1_network.rs`) replaces
  `EthereumNetworkBuilder`, and on a Profile-1 genesis it isolates reth's
  devp2p network whatever the command line says. It overrides the network
  config rather than refusing to start: the reth CLI defaults (discovery
  on, peer slots) would otherwise need every launcher to pass flags.
- **What the isolation turns off:**
  - discovery (discv4, discv5, DNS) and NAT;
  - boot nodes;
  - inbound and outbound slots (set to 0);
  - every peer outside the trusted set, which is empty (trusted-only mode).
- **A hole the functional check found.**
  - reth admits a trusted peer beyond the slot limits.
    `admin_addTrustedPeer` on two isolated nodes still connected them:
    `net_peerCount` 1 on both.
  - The builder therefore also installs `RefuseEveryPeer` as the `eth`
    handshake. It disconnects every peer (`UselessPeer`) before any `eth`
    message, so no session starts.
  - Rerun with the fix: still 0 peers 40 s after mutual
    `admin_addTrustedPeer`, and no discovery socket.
  - A warning is logged when the CLI asked for peers.
  - Logs: `/data/n42-build/p1net-check-logs/`, on ports 44500-45140.
- **When the engine is asked for a block it lacks.**
  - FCU to an unknown head: reth answers SYNCING and requests a download of
    that block (reth `tree/mod.rs:1419-1450`).
  - newPayload whose parent is missing: the block is buffered as SYNCING.
  - Backfill (the pipeline) starts only once a downloaded block, or a
    target's block number, is known (`backfill_sync_target` call sites,
    `tree/mod.rs:2163, 3042`).
  - With no peer, nothing downloads. The request stays pending, nothing is
    validated, and nothing is cached INVALID or penalised.
- **The orchestrator's own FCUs.**
  - Live finalize waits for `ExecutionReady`, i.e. the block imported
    (`consensus_loop.rs:1117`).
  - Range import and journal replay send FCUs after their sequential
    newPayloads.
- **Test.**
  `p1_network::tests::a_profile1_network_has_no_discovery_and_no_peers`.

### (c) mobileRegistryRoot

- **Answer.** n42-26 always writes zero, but other clients may not.
  - Our writers: the leader seals with `B256::ZERO`
    (`execution_bridge.rs:2148`), and so does the genesis
    (`profile1/mod.rs:546`).
  - The standard does not pin it to zero. B11 makes element 24 always
    present (`MIXED_PRODUCTION_STANDARD.md:239`). The item is OPEN: "the
    root is the proposer's statement, covered by the seal and the QC, not
    re-derived by followers" (:754). AM16 has gov5 followers carry the value
    (:777). Another producer may write a non-zero root.
- **How a non-zero root from another client is handled.**
  - A received block's raw header is remembered before its newPayload
    (`orchestrator/mod.rs:556`, `profile1_header.rs:907, 1015`), so the
    engine binding (`engine_validator.rs:349-370`) and the gate read the
    same root.
  - A newPayload whose root is not remembered fails the binding as a
    block-hash mismatch. reth returns INVALID through `on_new_payload_error`
    (`tree/mod.rs:3422`), which does not insert into the invalid-header
    cache, so a later retry with the header remembered succeeds.
- **Residual risk, not changed (the coordinator asked for a report first).**
  - The gate refuses a block as Layout only if the registry entry vanishes
    between binding and the gate. The registry holds 8,192 entries plus the
    durable store.
  - That refusal would be cached.
  - Proposed fix: have `N42Consensus::is_transient_error` mark the gate's
    Layout refusal transient (`tree/mod.rs:3388-3398`).

### (d) The leader's own block

- **Answer.** The leader runs newPayload on its own sealed block before the
  proposal is released (`execution_bridge.rs:2250`), and the gate admits it.
  - The sealed 24-element header is remembered first
    (`gov5_block.rs:784`), so the gate binds the hash.
  - The seal is the view leader's key, and the QC is the one the leader
    embedded.
- **Evidence.**
  - Perf branch run: every node gated every block, its own included:
    343-344 `admitted=true` and 0 `admitted=false` per node over 343
    commits.
  - AM37: all cases passed.

### Status (review follow-up)

- [x] (a) Verified; P1 epoch schedule refused at startup; epoch-crossing
  test on both gates
- [x] (b) reth devp2p isolated on Profile 1 (config and refusing handshake);
  test and functional check
- [x] (c) Reported; transient-Layout proposal pending a decision
- [x] (d) Verified

## Unbound headers are retryable, not INVALID (2026-12-03)

**Decision.** The coordinator ruled that a block whose `mobileRegistryRoot`
is not yet remembered should be retried, not cached INVALID. The standard
leaves B11 open, so Profile 1 does not pin the root to zero.

**Typed refusal.** The gate hook (`Profile1HeaderCheck`) now returns a typed
refusal instead of a string. Narrowness comes from the type: a message that
merely contains the same words is not treated as transient.
- `Profile1GateRefusal` (`adapter.rs:213`) has two variants:
  - `Unbound`: reth's header, completed with the remembered (or zero) root,
    does not hash to the hash reth holds it under. The block is not judged.
  - `Invalid`: a rule refusal, or no gate installed. This stays permanent.
- The hook wraps the refusal in `Profile1HeaderGateError` (`adapter.rs:232`,
  built at :364). It keeps the previous message text.
- `N42Consensus::is_transient_error` (`adapter.rs:643`) is true only for a
  downcast `Profile1HeaderGateError` holding `Unbound`. reth then skips the
  invalid-header cache (reth `tree/mod.rs:3388-3398`).
- The reth gate maps only its binding refusal (`Profile1Refusal::Layout`,
  raised solely where the 24-element hash does not match) to `Unbound`, and
  every other refusal to `Invalid` (`gate_refusal`,
  `profile1_reth_gate.rs:172`).

**Tests.**
- `adapter::tests::only_an_unbound_profile1_header_is_transient`: `Unbound`
  is transient. These are not: `Invalid`, "no gate", the same words in an
  untyped error, and an unrelated consensus error.
- `profile1_reth_gate::tests::only_an_unbound_header_is_a_retryable_refusal`:
  - a header under its Ethereum hash is `Unbound`;
  - a seal by another validator (B2) is `Invalid`;
  - a QC cut to one signer is `Invalid`.
- Flow, in `profile1_import.rs`
  `profile1_header_gate_runs_on_every_reth_intake_path`:
  - B2 through `N42Consensus` is not transient.
  - A valid block resealed with a non-zero `mobileRegistryRoot` that is not
    remembered is refused as "not held under its Profile-1 header hash".
    That refusal is transient, and the same header is admitted once
    `remember_gov5_native_header` has its encoding.
