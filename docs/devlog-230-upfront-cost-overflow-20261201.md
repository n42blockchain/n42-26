# devlog-230: an overflowing up-front cost makes a transaction invalid (2026-12-01)

## 1. Why

The vendored evm2 (`vendor/dependency-repairs/evm2-66687c18`) computes a transaction's up-front
cost with `saturating_add` before the sender's balance check:

| File | Line | Expression |
|---|---|---|
| `src/ethereum/legacy.rs` | 66 | `max_gas_cost.saturating_add(tx.value)` |
| `src/ethereum/eip2930.rs` | 74 | `max_gas_cost.saturating_add(tx.value)` |
| `src/ethereum/eip1559.rs` | 79 | `max_gas_cost.saturating_add(tx.value)` |
| `src/ethereum/eip4844.rs` | 90 | `max_gas_cost.saturating_add(max_blob_gas_cost).saturating_add(tx.value)` |
| `src/ethereum/eip7702.rs` | 91 | `max_gas_cost.saturating_add(tx.value)` |

The sum goes to `validate_sender_and_bump_nonce` (`src/ethereum/mod.rs:432-458`), which refuses only
`balance < max_upfront`. With a balance of `2^256 - 1` and a value of `2^256 - 1` the cost saturates
to `2^256 - 1`, the check passes, and the block is VALID on n42-26. gov5, geth (`buyGas`) and revm
(`OverflowPaymentInTransaction`) refuse the transaction, so the block is INVALID for them: a chain
split.

The lines are identical at the v1.3.1 pin `1e35881` and at origin/main `19faa63` (and the pin is an
ancestor of main).

Coordinator ruling: an overflowing up-front cost (max gas cost + value, + max blob cost for type 3)
makes the transaction invalid, unconditionally: not gated on Profile 1, on every chain.

## 2. Design

Constraint: nothing under `vendor/` changes. The fix must sit in n42-26's code at a point every
execution path passes before evm2's validation.

### Choke point: the transaction registry of `N42EvmFactory`

Every evm2 EVM n42-26 builds comes from reth's `EthBlockExecutorFactory::build_evm` /
`reconfigure_evm` (`reth/crates/ethereum/evm/src/factory.rs:289`, `:320`), which take the
transaction registry from the EVM factory: `N42EvmFactory::tx_registry` →
`n42_tx_registry` (`crates/n42-execution/src/evm_factory.rs:76-88`). `N42EvmConfig` (`evm_config.rs:30`,
`:146`) is the only config the node, the builders and the mobile verifier use, and it always carries an
`N42EvmFactory`. So wrapping that registry covers:

- block import (engine tree / `BasicBlockExecutor`),
- the builders: `native_payload::default_n42_payload`, `parallel_payload` (both `evm_with_env` /
  `builder_for_next_block` on the node's config; `with_jit_support` changes only the interpreter
  runner, not the registry),
- the parallel / deferred import and `parallel_build` (their batch EVMs are `config.evm_with_env`),
- the direct-transfer batch path (`direct_transfer.rs:427` already computes the cost with
  `checked_mul`/`checked_add` and falls back to evm2 on overflow, which now refuses),
- the transfer fast path (`fast_transfer::registry` is wrapped too: the guard is applied last),
- the mobile verifier (`n42-mobile/src/verifier.rs:112`, `:492`: `N42EvmConfig::new`),
- `eth_call` / tracing (same config).

`upfront_cost::guard_registry` (`crates/n42-execution/src/upfront_cost.rs:70`) re-registers types 0-4
with `UpfrontCostGuard`, a `TxHandler` over the whole `TxEnvelope` that runs the check and then the
registered handler (`AnyTxHandler::validate` / `execute`). A 0x50 transaction executes as type 2
(`n42-tx-types/src/execution.rs`), so it is covered.

On overflow the guard returns `HandlerError::InsufficientFunds { fee: U256::MAX, balance }`
(`upfront_cost.rs:95-103`). evm2's `EthInvalidTxError::try_from` (`src/block/ethereum/execution.rs:97-125`)
maps it to `BlockValidationError::InvalidTx`: the import refuses the block, the builders' `InvalidTx`
arm (`native_payload.rs:353`, `parallel_payload.rs:726`) skips the transaction and its descendants, and
the RPC maps it to geth's "insufficient funds", the class geth reports the overflow in.

The check (`max_upfront_cost`, `upfront_cost.rs:51`): `U256(gas_limit) * U256(max_fee_per_gas)`
(`max_fee_per_gas` is the gas price for types 0/1, matching evm2), plus
`blob_count * DATA_GAS_PER_BLOB * max_fee_per_blob_gas`, plus `value`, every step checked.

Field widths: `gas_limit` is `u64` and every fee is `u128`, so `gas_limit * max_fee_per_gas < 2^192`;
blob count `< 2^64`, `DATA_GAS_PER_BLOB = 2^17`, so the blob cost `< 2^209` and gas + blob
`< 2^210`. Neither product nor their sum can overflow; only the value can push the total past
`2^256 - 1`. evm2's unchecked `*` on those products is therefore sound.

### Pool admission

reth's pool also saturates (`EthPooledTransaction::new`, and n42's copy
`N42PooledTransaction::new`, `native_pool.rs:54-63`), so a sender with `2^256 - 1` would be admitted.
Two n42 entries:

- the validator: built with `build` instead of `build_with_tasks`, given
  `set_additional_stateless_validation(check_upfront_cost)`, then spawned with
  `TransactionValidationTaskExecutor::spawn` as `build_with_tasks` did (`pool.rs:157-171`);
- the trusted ingest `DirectPoolIngest::add_prevalidated` (`ingest.rs:184`), which skips the validator:
  an overflowing transaction becomes `TransactionValidationOutcome::Invalid`.

The refusal is `InvalidPoolTransactionError::Other(UpfrontCostOverflow)` (`native_pool.rs:87-114`),
`is_bad_transaction() == true` (intrinsically invalid, whatever the state).

### Alternatives considered

- Patch evm2's five lines to `checked_add`: forbidden (vendor rule). The diff would have been
  `max_gas_cost.checked_add(tx.value).ok_or(HandlerError::InsufficientFunds{..})?` in each file.
- A `TxHandlerHooks` type with the check in `adjust_intrinsic_gas`: needs every handler re-registered
  with the new hooks type, including the fast path's; the registry wrapper composes with any registry.
- Wrapping reth's `BlockExecutor::execute_transaction`: misses `eth_call` and evm-level users such as
  the batch EVMs of `parallel_build`.

Profile 1 also has the deferred-includability check (`n42-consensus-service/src/deferred_check.rs:376-385`),
which already uses checked arithmetic and refuses the same transactions before execution on P1.

## 3. Tests

`crates/n42-execution/src/upfront_cost/tests.rs` (blocks through `BasicBlockExecutor` over
`N42EvmConfig`, mainnet spec with Prague, fast path off and on):

- `every_type_with_an_overflowing_cost_makes_the_block_invalid`: legacy, 2930, 1559, 4844, 7702;
  sender balance `2^256 - 1`, value `2^256 - 1` → `InvalidTx` "lack of funds".
- `a_blob_cost_that_tips_the_sum_over_makes_the_block_invalid`: gas + value exactly `2^256 - 1`, the
  blob cost overflows.
- `a_cost_of_exactly_the_maximum_still_executes`: control per type, value `2^256 - 1 - gas cost
  (- blob cost)`, balance `2^256 - 1` → executes, the recipient gets the value.
- `n42_rs_vector_refuse_balance_value_overflow`: n42-rs vector (origin/main b24284521,
  `p1_includability_vectors.json`), raw tx decoded, sender `0xdECb…2876` recovered, chain 1144.
- `the_cost_arithmetic`: the sum, the limit, and the `u64 * u128 < 2^192` width bound.

`crates/n42-node/tests/upfront_cost_overflow.rs` (gov5 standard genesis + the vector sender at
`2^256 - 1`):

- `the_builder_skips_it_on_a_plain_chain`: `default_n42_payload` with the vector tx (higher tip) and an
  ordinary transfer in the pool (mock validator) → the block holds only the transfer, 0 includability
  refusals (execution refused it).
- `the_builder_skips_it_on_profile1`: same, P1 chain → only the transfer; the includability filter
  refused it (1).
- `the_import_refuses_a_block_carrying_it`: both chains, `BasicBlockExecutor`, fast path off and on.
- `the_pool_does_not_admit_it`: `check_upfront_cost` and `add_prevalidated`.

Mutations:

| Mutation | Fails |
|---|---|
| `n42_tx_registry` returns `base` (no guard) | n42-execution: `every_type_…`, `a_blob_cost_…`, `n42_rs_vector_…` (the block executed); n42-node: `the_builder_skips_it_on_a_plain_chain`, `the_import_refuses_a_block_carrying_it` |
| `check_upfront_cost` always `Ok` | `the_pool_does_not_admit_it` |

Suites: `cargo test -p n42-execution -p n42-node -p n42-mobile` all pass; clippy `-D warnings` on all
targets of the three crates is clean.

## 4. Status

- [x] Registry guard for types 0-4 in `N42EvmFactory` (all execution paths)
- [x] Pool validator stateless check and trusted-ingest filter
- [x] Tests per type, blob case, controls, n42-rs vector, builder (plain and P1), import, pool
- [x] Mutations confirmed

## 5. Next

- The commit applies to the v1.3.1 pin `1e35881` unchanged (the vendored evm2 and every touched file
  are identical there); backport if the pin ships again.
- If evm2 is ever re-vendored or bumped, the guard stays; upstream evm2 should take `checked_add`.
