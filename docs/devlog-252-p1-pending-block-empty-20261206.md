# devlog-252: Profile 1 — the JSON-RPC `pending` block is empty (2026-12-06)

## Problem

reth answers the `pending` tag from a block it builds locally out of the
transaction pool (`--rpc.pending-block full`, reth's default;
`LoadPendingBlock::build_block` in `rpc-eth-api/src/helpers/pending_block.rs`).
That builder applies none of the Profile-1 includability rules. It executed a
self-sponsored type-4 transaction that no Profile-1 leader will include, so
`pending` reads showed a nonce and a balance the chain never reaches.

PR #135 (merged as 3d16f233, which this branch is rebased onto) refuses a
self-sponsored type-4 transaction at pool admission. It also replaces
`eth_getTransactionCount(.., "pending")` with the latest nonce plus the
sender's own pooled transactions (`p1_admission::pending_nonce_module`).
This change covers the other `pending` reads. The pool-built block can still
include other transactions that are not includable on Profile 1, and pool
admission is not the includability rule set.

## Design

- The reth setting is `--rpc.pending-block <full|empty|none>`
  (`RpcServerArgs::rpc_pending_block`, type
  `reth_rpc_eth_types::builder::config::PendingBlockKind`; it reaches
  the `EthApi` settings through `RethRpcServerConfig::eth_config` and
  `EthConfig::pending_block_kind`).
  With `empty`, `build_block` skips the pool loop, so the `pending` block is
  the latest block's successor with no transactions. Its environment has no
  withdrawals (reth's `BuildPendingEnv` gives an empty list), so it pays no
  Profile-1 rewards either. Only the pre-execution system calls run
  (EIP-4788 beacon root with a zero root, EIP-2935 history), and they touch
  only the system contracts' storage.
- On a Profile-1 genesis (`n42_chainspec::profile1::genesis_declares_profile`),
  n42-node changes `node`'s pending block from reth's default `full` to
  `empty` after parsing and before `cli.run`. That is the same point where the
  AM39, ungated-intake and `--rpc.forwarder` refusals run. An explicit
  `--rpc.pending-block full` (either spelling, any case) is refused with a
  message that names the flag. An explicit `empty` or `none` is kept: `none`
  is also safe, because `pending` state reads then fall back to the provider's
  pending state, which is the latest state. Native chains are unchanged.
- To tell the operator's flag from the default, the argument vector is
  matched once more with clap (`Cli::command().try_get_matches_from`), and
  `ValueSource` is read for the `rpc_pending_block` id of the `node`
  subcommand. Scanning the raw strings would miss `--rpc.pending-block=full`
  and similar forms.
- Rejected alternatives:
  - A global default (`DefaultRpcServerArgs::with_rpc_pending_block`). It is
    process-wide and must be set before parsing, when the chain is not yet
    known.
  - A replacement `eth_` module or middleware that rewrites `pending` to
    `latest`. It is larger, and `eth_getBlockByNumber("pending")` and the
    filters would change meaning.
  - A reth patch: not needed, because the setting already exists.

## What `pending` does in reth 2.11 (found by the test)

- Account reads (`eth_getBalance`, `eth_getCode`, `eth_getStorageAt`,
  `eth_getProof`, ...) go through `spawn_blocking_io_with_state`, which uses
  the pending block's state (`state_with_block_appended`). These are the
  reads that showed the pool's transactions under `full`.
- `eth_call`, `eth_estimateGas` and the like use `evm_env_at(pending)`. For a
  locally built pending block this returns the next block's environment and
  the **latest block hash** as the state. So in reth 2.11 these reads already
  ran on the latest state under `full`. The test checks them in both modes.
- `eth_getTransactionCount(.., "pending")` is the account nonce in the
  pending state, plus the sender's consecutive pool transactions. Under
  `empty` that is the latest nonce plus the pool, which is the same rule as
  #135. On Profile 1, #135's replacement module answers this method anyway,
  and this change does not touch it.
- On Profile 1, JSON-RPC `latest` is the committed head N (devlog-247
  middleware). `pending` is built on reth's canonical head. On a leader that
  head can be the certified block N+1 for a moment, and then `pending` reads
  answer at N+1's state, not N's. This was already true before this change.
  The change does not alter it, because no pool transaction is involved.

## Implementation

- `bin/n42-node/src/rpc_pending_block.rs`: `pending_block_set_by_operator`
  (the clap `ValueSource` check) and `profile1_pending_block` (the default
  change and the refusal).
- `bin/n42-node/src/main.rs`: reads the flag's source before `parse_from`,
  and applies `profile1_pending_block` after the forwarder refusal
  (`cli` becomes `mut`).
- `bin/n42-node/Cargo.toml`: adds `reth-rpc-eth-types` for
  `PendingBlockKind`.

## Tests

- `n42-node-bin` (bin unit tests, 47 in total, 4 new):
  - `the_operators_flag_is_told_from_the_default`
  - `profile1_runs_an_empty_pending_block_and_refuses_full`: default -> empty;
    `empty` and `none` are kept; `full`, `=full` and `FULL` are refused.
  - `other_chains_are_unchanged`: `dev` keeps `full`, and every explicit
    value is honoured.
  - `other_commands_pass_on_profile1`
- `n42-node --test profile1_pending_block` (2 new). This uses reth's real
  `eth_` JSON-RPC module over N42 RPC types and `N42EvmConfig`, a reth
  database initialised with V10's standard genesis as a Profile-1 chain
  (`BlockchainProvider`), and a reth pool holding one transfer:
  - `profile1_pending_reads_answer_the_latest_state`: under `empty`,
    `eth_getBalance` (sender and recipient), `eth_call`, `eth_getCode`,
    `eth_getStorageAt` and `eth_estimateGas` at `pending` all equal `latest`,
    and the `pending` block has no transactions. Control under `full`: the
    transfer is in the `pending` block, and both balances at `pending` show
    it.
  - `native_pending_reads_keep_the_pool_built_block`: the same genesis
    without `n42Profile`, under `full`, still shows the transfer in
    `pending`.
- Manual check: `n42-node node --chain <AM39 Profile-1 genesis>
  --rpc.pending-block full` (and `=full`) exits 1 with the refusal, before
  any datadir is created.
- Problems found while writing the test:
  - A 21 000-gas transfer to a new account fails on Amsterdam, because of the
    EIP-8037 state gas for account creation. The recipient is therefore
    pre-funded with 1 wei.
  - The `eth_call` control could not differ, because of the `evm_env_at`
    behaviour described above.

## Status

- [x] Profile 1 defaults to `empty` and refuses `full`; native chains are unchanged
- [x] Tests (CLI and JSON-RPC), clippy `-D warnings` on `n42-node` and `n42-node-bin`
- [ ] Optional follow-up: answer `pending` at the committed head on Profile 1
  (the leader's N+1 window above), if the coordinator wants it
