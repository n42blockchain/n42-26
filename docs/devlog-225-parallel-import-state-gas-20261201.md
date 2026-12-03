# devlog-225: parallel import inclusion check, EIP-8037 state dimension (2026-12-01)

## 1. Why

The EIP-8037 comparison with gov5 at the v1.3.1 pin (1e35881) matched on every point. It did find one
place where n42-26's own code differs from the stock executor: `InclusionGas` in
`n42-execution::parallel_build`. This is the parallel import's replay of `validate_transaction_gas_limit`,
which the receipts' commit skips. It checked one counter, `min(gasLimit, 2^24) ≤ limit − cumulative`.

The stock check with EIP-8037 keeps two counters:
- the capped limit must fit the regular gas left;
- the whole limit must fit the state gas left.

A transfer with a gasLimit above the block gas limit (≤ 2^32 − 1, e.g. 1e9 on a 480M block) passes the
one-counter check and is refused by the stock executor.

**Reachability.** The gap is not reachable today. `execute_batches` returns `Refused::Fork` whenever the
version has EIP-2780 or EIP-8037, and the import then runs serially through the stock executor. This
holds at the pin too (`parallel_build.rs:397`). The parallel import is also `N42_PARALLEL_IMPORT`-only,
and V14-4 refuses that name on Profile 1. The coordinator (n42-90) asked for the check anyway as a
non-urgent main PR. It is not a pin change.

## 2. Change

- `InclusionGas` now carries `separate_block_gas`, set from `EvmFeatures::EIP8037` as the stock executor
  does, and `fits` reproduces `validate_transaction_gas_limit` in both regimes.
- `BlockGasUsed { cumulative, regular, state }` accumulates the same three numbers as `record_receipt`:
  `tx_gas_used`, `execution_gas_spent` and `state_gas_spent`.
- `InclusionGas::new` builds the check from its parts for tests.

## 3. Test

`the_inclusion_check_follows_the_stock_executor_in_both_regimes` covers:
- the one-counter regime;
- a 1e9 limit in both regimes;
- the regular and state bounds;
- five 65,536-byte creates at gasLimit 101M (100,453,680 state gas each), where the fifth does not fit a
  480M block.

Both mutations fail it:
- dropping the state check;
- reading the regular bound against the receipt counter.

## 4. Next

- The pin's serial builder with five pending 65,536-byte creates (at most four in the block, and the
  block imports) is being checked on `test/eip8037-pin`.
- The pool's answer for the 1e9-gas transfer is being checked there as well.
