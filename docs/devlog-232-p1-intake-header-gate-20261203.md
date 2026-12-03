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
  embedded QC twice (orchestrator gate and reth gate), a few ms of BLS work on
  a blocking thread per block. If it shows in profiles, a hash-keyed cache of
  headers the orchestrator gate admitted could let the reth gate skip them.
- The reth gate's B1 ancestry is lenient when undecided; a provider-backed
  header lookup would decide more walks after a restart.
- devp2p cannot carry a Profile-1 chain (the eth wire header is not the
  24-element header and is hashed differently). If peer sync over reth's
  network is ever wanted, it needs a Profile-1 header type in reth's
  primitives: a reth-level change, out of scope here.
