# devlog-231: evm2 vendor repair, an overflowing up-front cost is invalid (2026-12-01)

## 1. Approval: an exception to the no-vendor-edit rule

The owner approved adopting n42-rs's evm2 vendor repair on 2026-12-01. This is an explicit exception
to the project rule that nothing under `vendor/` is changed by hand. The exception covers only the
change below, taken byte for byte from n42-rs.

## 2. What and from where

- Source: n42-rs commit `645b174a4` ("fix(evm2): make an overflowing up-front cost an invalid
  transaction", branch `fix/evm2-upfront-overflow`). Its vendor diff is applied unchanged to
  `vendor/dependency-repairs/evm2-66687c18`.
- `N42-PROVENANCE.md` is n42-rs main `ce2e348e2`'s client-neutral text, which replaced the
  rs-specific wording of `645b174a4`.
- Tree identity of `vendor/dependency-repairs/evm2-66687c18`:

| Tree | Hash |
|---|---|
| n42-26 origin/main `19faa63` (before) | `3bcadc0a08d632531e200aa92713ce6fcb8777be` |
| n42-rs `645b174a4` | `b1548a9db54061a64dea84d3460cabb0225fa842` |
| n42-rs main `ce2e348e2` = this commit | `8a89b9c54c6cdfcca357d2eb5ca14c52d9140c8a` |

The n42-26 copy is identical to n42-rs `ce2e348e2`. Check it with
`git rev-parse HEAD:vendor/dependency-repairs/evm2-66687c18`.

The repair:
- New `ethereum::checked_max_upfront_cost` and `checked_max_blob_gas_cost` (`src/ethereum/mod.rs`)
  compute `gas_limit * fee + blob cost + value` in checked U256 arithmetic.
- The five handlers (`legacy.rs`, `eip2930.rs`, `eip1559.rs`, `eip4844.rs`, `eip7702.rs`) use them in
  place of `saturating_add`.
- On overflow the new `HandlerError::OverflowPaymentInTransaction` ("overflow payment in
  transaction", `src/evm/registry.rs`) is returned. `EthInvalidTxError::try_from`
  (`src/block/ethereum/execution.rs`) classes it as an invalid transaction, so the executor reports
  `BlockValidationError::InvalidTx`: import refuses the block, and the builders skip the transaction.
- `N42-PATCH.diff` is updated to match.

## 3. Relation to PR #102 (registry guard)

PR #102 (`n42_execution::upfront_cost`, the guard over every handler of `N42EvmFactory`'s registry)
stays as defence in depth. With both in place the guard runs first and refuses with
`InsufficientFunds` ("lack of funds"). The verdict is the same (invalid transaction, invalid block,
the builder skips it); only the message differs. This branch is origin/main plus the vendor repair
and does not contain the guard. Its test exercises evm2 alone.

## 4. Tests

`crates/n42-execution/tests/evm2_upfront_overflow.rs` is ported from #102's
`upfront_cost/tests.rs` with no dependency on the guard. It runs `BasicBlockExecutor` over
`N42EvmConfig`, with the fast path off and on:
- `every_type_with_an_overflowing_cost_makes_the_block_invalid`: legacy, 2930, 1559, 4844, 7702 with
  balance and value at `2^256 - 1` → `InvalidTx`, "overflow payment".
- `a_blob_cost_that_tips_the_sum_over_makes_the_block_invalid`.
- `a_cost_of_exactly_the_maximum_still_executes`: the control for each type.
- `n42_rs_vector_refuse_balance_value_overflow`: n42-rs `p1_includability_vectors.json` (origin/main
  `b24284521`), chain 1144.
- `the_field_widths_cannot_overflow_the_gas_cost`.

Mutation: `eip1559.rs` reverted to `saturating_add` → `every_type_…` (Eip1559) and
`n42_rs_vector_…` fail ("the block executed"). After restoring the file the tree hash is
`8a89b9c5…` again and the tests pass.

`cargo test -p n42-execution` passes. Clippy `-D warnings` on all targets of n42-execution is clean.

## 5. Next

- If evm2 is re-vendored or bumped, carry the repair again or confirm that upstream checks the sum.
- `DEVLOG.md` here sits next to #102's devlog-230 line; whichever merges second resolves the
  one-line conflict.

## Update 2026-12-03: after #102 merged

After origin/main was merged in, #102's registry guard runs before evm2's handlers. It refused the overflowing transactions first, with its own lack-of-funds error. So `tests/evm2_upfront_overflow.rs` no longer reached the vendored repair (3 of 5 tests failed on the message).

`N42EvmFactory::without_upfront_cost_guard()` is added for this. It is `#[doc(hidden)]`, test only, and never set by a node; it returns the registry without the guard. The test builds its factory with it, so it still exercises evm2's own `OverflowPaymentInTransaction`. The node keeps both layers.
