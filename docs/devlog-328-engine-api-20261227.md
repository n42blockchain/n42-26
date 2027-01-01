# devlog-328: the Engine API tests against the node program (2026-12-27)

## What and why

devlog-325 runs Ethereum's execution tests (EEST) in process. What a consensus
client sees, the answers of the Engine API over HTTP, was not covered. Two more
suites of `crates/n42-node/tests/eest_fixtures.rs` start the node program for
every case (`tests/common/eest_node.rs`), with a genesis made from the fixture
and a JWT secret, and one more runs in process:

| Test | Fixtures | Checked |
|---|---|---|
| `eest_engine_api_payloads` | `blockchain_tests_engine` | status, error code and `latestValidHash` of each `engine_newPayload`, the fork choice after it |
| `eest_engine_api_reorg` | `blockchain_tests_engine_reorg` | every step: payloads, fork choice, payload building, pool; head, canonical blocks, state, receipts, transactions and logs over `eth_*` |
| `eest_transaction_tests` | `transaction_tests` | the steps of `eth_sendRawTransaction` on every fork: admitted with the right sender, or refused |

The first two are `#[ignore]`d, as they need `N42_EEST_NODE`, the program.

`N42_ETHEREUM_EL=1` starts the program as an execution client alone: no
consensus of ours, no validator set, reth's own engine defaults. It is refused
on a chain with an N42 mark.

## The head that moves back

The execution APIs ask that a forkchoice update to an older block of the chain
moves the head there. reth answers VALID and leaves the head; its switch
`--engine.allow-unwind-canonical-header` alone had no effect. The patch
`reth-ethereum-head-moves-back` (taken over from n42-rs) makes the switch do it: the
head, safe and finalized blocks follow, the pool and the subscribers hear of the
blocks that went, and blocks above the head leave the disk before the answer.
A range download checks links only, so that an invalid ancestor is judged by the
engine and reported as INVALID.

Ethereum mode sets the switch. An N42 chain refuses to start with it, so
nothing changes there. One part of the patch has no switch: a backfill that ends
right below a buffered block connects that block instead of asking for the head
again. Backfill needs blocks from devp2p peers.

Alternative: leave it to the operator's flag. Not taken, as a plain start would
then fail the specification.

## Found on the way

- Our engine defaults (persist at once, 1 GiB cache) are for our own chains;
  under them some reorgs of the suite found blocks missing. Ethereum mode keeps reth's.
- **A receipt of a block that went.** The RPC cache hears of a reorg after the forkchoice update is
  answered. For some milliseconds `eth_getTransactionReceipt` and `eth_getTransactionByHash` could give a
  transaction with the block it was in before (one case in about ten runs of the suite). The patch
  `reth-rpc-cache-canonical-transaction` makes the cache pass over a block that is not on the chain, and the
  provider answers. This applies to every chain.
- The envelope decoder names one reason for every bad legacy transaction. The
  test asks the legacy decoder for the real one, so that refusals can be read by rule.

- **The subcommands use the node's types.** The node stores a transaction behind one tag byte. The program
  gives its own node type to every subcommand (`run_with_components`), so `import`, `stage`, `prune`, `db` and
  `re-execute` use the node's types and rules on every chain. Profile 1 refuses the importing ones.
- `eth_config` and the module `testing` were not registered. An Ethereum chain has them now, the second only
  when it is named in `--http.api`.

- An unoptimised `cargo test` with the fixtures runs with `RUST_MIN_STACK=67108864`.

- **The reason of a refusal.** Hive compares it where it has a table for the client. The patch
  `reth-engine-access-list-rules` checks a block access list's rules on order and uniqueness before the execution
  (`alloy_eip7928::validate_block_access_list`), so that a list that breaks one is named as the reason. Accounts out
  of order stay with the comparison of the hash, which the specification names for them. The block's parent stays the
  `latestValidHash`. The runner compares the reasons that this node names itself (`named`).

## Forks before Amsterdam

The runner knows every network name of the releases, from Frontier to BPO4, and the older versions of
`engine_newPayload`. Release v21.0.3 holds all forks and is the one that binds. v5.4.0 is run beside it; some of its creation
cases, which v21.0.3 no longer has, are named one by one in the file `N42_EEST_EXCEPTIONS` points at. A failure that is not named is red, and so is a named case that passes.

## Other fixture kinds

- `blockchain_tests_engine_x`: the same blocks with shared genesis states, a way to
  save starts. No new check for a client; not run.
- `blockchain_tests_sync`: two clients and devp2p; belongs to Hive.

## State and next

Release v21.0.3, 0 failed, 0 skipped: against the program the 27,085 Amsterdam cases of
`blockchain_tests_engine` and all 416 of `blockchain_tests_engine_reorg` (ten times in a row); in process, on all
forks, 83,559 of `state_tests`, 104,901 of `blockchain_tests`, 83,694 of `blockchain_tests_engine` and 750 of `transaction_tests`.

`N42_EEST_CONTROL=1` covers the new suites too: beside each step's real expectation an altered one is tried,
and it must be refused. The results are of the program and in process; none is a Hive result.

Next: older forks from release v5.4.0, then Hive with a client of our own (G4).

## RPC answers (2026-12-30)

Hive's `rpc-compat` found 13 of 471 answers that differ from the execution API's own tests. Six are mended here,
on an Ethereum chain (`N42_ETHEREUM_EL`) only; every other chain keeps reth's answers.

- The patch `reth-ethereum-rpc-answers` holds five of them behind the switch `use_ethereum_answers`, which the
  node turns on. It changes RPC crates only. `eth_getStorageValues` refuses a request without a slot (reth's main
  does so too; the condition goes with the next release). `eth_simulateV1` refuses a block override it does not
  know and a difficulty after the merge, lets code that is set on a precompile replace it, and shows the block's
  blob base fee without validation.
- The blob base fee belongs to the block in the EVM. A blob call without a cap pays none, so one such call makes
  the fee zero for its whole simulated block, as it was for every block before. A fee per call would need a new
  method on reth's `Evm` trait, which also serves the blocks of the chain.
- reth can only move a precompile. A replaced one is moved to the hash of its address.
- `debug_getRawTransaction` refuses a hash without `0x` (`n42_node::ethereum_rpc`).

The other seven are receipts of blocks before Byzantium. They want the state root after each transaction, which
reth does not store: a named difference, counted as failed.
