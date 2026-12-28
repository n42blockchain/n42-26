# devlog-325: the Ethereum execution tests through the node's executor and import path (2026-12-27)

## What and why

A genesis without N42 settings runs the node in Ethereum's mode: the header
rules, the MPT state root and the payload checks are reth's, the executor is
`N42EvmConfig`. `crates/n42-node/tests/eest_fixtures.rs` runs the released
Ethereum execution tests (EEST) through exactly these parts, in process:

| Test | Path | Checked |
|---|---|---|
| `eest_state_tests` | `N42EvmConfig`'s block executor, one transaction | accepted or refused, state root, logs hash, receipt status and gas |
| `eest_blockchain_tests` | RLP blocks → `BasicEngineValidator` with `N42Consensus`, `N42EvmConfig`, `N42EngineValidator` | genesis hash, accepted or refused, last block hash, accounts of the post state |
| `eest_blockchain_tests_payloads` | the same, from `engine_newPayload` parameters with the block access list | the same, and the payload's version fields (V5, and V4 before the change to Amsterdam) |

Not covered: the statuses and error codes of the Engine API, fork choice, and
Hive. A result here is no Hive result.

Alternatives: reth's own `ef-tests` runner uses reth's executor and consensus,
so it doesn't test ours; Hive starts a whole node per case and is the next step.

## How to run

```bash
N42_EEST_FIXTURES=<directory with state_tests, blockchain_tests, blockchain_tests_engine> \
  cargo test --release -p n42-node --test eest_fixtures -- --nocapture --test-threads 1
```

`N42_EEST_FILTER` picks paths, `N42_EEST_THREADS` the workers. `N42_REQUIRE_CORPORA=1`
makes a missing directory a failure. `totals.json` in it, counted from the files by
another program, gives the cases each suite must run. `N42_EEST_CONTROL=1` alters each expected
result (state root; for blocks also receipts root and gas used) and demands
that every alteration is caught. A case that panics fails; the others go on.

## Found and mended

- **Request contracts without code.** EIP-7002, EIP-7251 and EIP-8282 make a
  block invalid when their contract has no code. evm2's system call of such an
  account succeeds with no output, so the block passed (two cases failed).
  `TrackingExecutor` now checks the code before the end-of-block calls: two
  contracts from Prague, four from Amsterdam. Eight tests on a Prague chain
  got the two contracts in their parent state. The check is on Ethereum chains
  only, by the same predicate that switches the EIP-8282 calls; the rules of
  N42-native chains are unchanged.

- **0x0302 on a chain without an N42 mark.** The randomness precompile was
  there on every chain but a Profile-1 one, the dev chain included; Ethereum
  has an ordinary account at that address. `randomness_precompile_active` now
  asks for the N42 mark too, and the direct transfer path asks the same
  function. Marked chains keep the precompile.
- **One datadir, two modes.** An N42 mark in the genesis changes the rules but
  not always the genesis hash, the only thing reth compares. The node now
  writes `n42_chain_mode` (`n42` or `ethereum`) into its datadir and refuses a
  datadir of the other mode before it opens the database. A datadir without
  the file, from an earlier version, gets the mode of its next start.

## Notes on the runner

- Amsterdam's own blob schedule entry is left out of the composed genesis, as
  the official simulators do; else it overrides BPO forks of the same time.
- Each case has its own engine, so the cross-block cache is 1 MiB.
- The overlay manager must get its own worker pool, as the node's launcher
  gives it. With the default manager an overlay is computed on the pool of the
  transaction workers; there `rayon::join` can pick up a transaction that waits
  for the same overlay, and the import stands still.

## State and next

G1 (state tests) and G2 (blocks) run in process. Next: the Engine API in process (G3), then Hive (G4).
