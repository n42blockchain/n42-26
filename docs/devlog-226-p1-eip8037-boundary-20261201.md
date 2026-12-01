# devlog-226: Profile-1 EIP-8037 boundary tests against gov5 (2026-12-01)

## 1. Why

The coordinator (n42-90) asked each client to show its EIP-8037 behaviour on Profile 1 from code and a
measured table: state gas, the 2^24 execution cap, block gas = max(cumExec, cumState), and code-size
limits. mxevm leg A compares the three clients on deploy-size rungs; any disagreement would be a
consensus split. The tests were first written at the v1.3.1 pin (1e35881, local branch
`test/eip8037-pin`) and pass unchanged on main.

## 2. Tests

### `crates/n42-node/tests/profile1_deploy_size.rs`

Executes gov5's `TestProfile1DeploySizeBoundary` transaction on gov5's standard genesis through
`N42EvmConfig`'s block executor. The genesis is byte-identical to gov5 0e4e0342. The transaction is a
type-2 create with initcode `62 <N> 5f f3`. The test asserts gov5's table to the gas:

| N | gasLimit | status | receipt gasUsed | exec | state |
|---|---|---|---|---|---|
| 10,827 | 2^24 | ok | 16,776,276 | 27,366 | 16,748,910 |
| 10,828 | 2^24 | fail | 16,777,216 | 16,777,216 | 0 |
| 16,384 | 200M | ok | 25,280,319 | 29,199 | 25,251,120 |
| 24,576 | 200M | ok | 37,817,023 | 32,143 | 37,784,880 |
| 65,536 | 200M | ok | 100,504,383 | 50,703 | 100,453,680 |
| 65,537 | 200M | fail | 16,777,216 | 16,777,216 | 0 |

It also asserts:
- 1,530 gas per byte and 183,600 per new account;
- block gasUsed = max(exec, state);
- the minimal gasLimits: 10,827 bytes is the most that deploys at 2^24, and 65,536 bytes needs at least
  100,504,383.

### `crates/n42-node/tests/profile1_state_dim_builder.rs`

Drives the real P1 leader builder `native_payload::default_n42_payload` with a reth pool.
- **Five 65,536-byte creates at gasLimit 101M:** the block holds four (gasUsed 401,814,720) and the
  fifth stays pending. P1's includability filter (Σ gasLimit ≤ block gas limit, the deferred plan) stops
  it before the two-dimension check. The block imports through the stock executor and is accepted by
  `deferred_tx_plan`. A five-create block is refused by both.
- **A transfer with gasLimit 1e9:** the pool rejects it at admission (`ExceedsGasLimit`), and the stock
  inclusion check refuses it on the state branch.

Simulated parts: a mock provider holding the genesis state, a mock validator in the builder pools
(admission is tested separately with the real validator), and skip-state-root.

## 3. Status

Both files pass on main. Cases with declared limits that sum above the block (three transfers at 170M
each) follow in this PR when ready.

## 4. Builder filter = pre-vote check: property test

gov5 found that its builder fills a block up to the gas actually used, while its pre-vote check limits the
sum of declared gas limits. A gov5 leader can therefore build a block its own followers refuse. The
standard (AM19, A13/E6) makes the declared-limit sum normative.

In n42-26 the builder already applies the includability filter, `IncludabilityFilter`
(n42-consensus-service `deferred_check.rs:408`), before its own two-dimension gas check
(`native_payload.rs:193-236`, commit at `:414`). The filter and the follower check are not one function:
- the filter calls `deferred_tx_plan` on each transaction alone for the stateless rules (sender recovery,
  blob, fee cap vs tip and base fee, intrinsic gas);
- it calls `check_sender_states` for the sender rules (code, nonce, funds);
- it keeps its own running state: the sum of gas limits, per-sender next nonce and worst-case cost
  (Σ gasLimit·feeCap + value), and credits from earlier transactions.

There was one fixed case (`builder_filter_matches_the_check`) and no randomized test.

New `crates/n42-consensus-service/tests/includability_property.rs`:
- `every_block_the_filter_builds_passes_the_pre_vote_check` runs 4,000 seeded pools (splitmix64) of up to
  24 transactions each. The pools have 6 senders (one with code), mostly in-order nonces with gaps and
  repeats, gas limits from 12,000 to 480M on 480M / 30M / 100k blocks, fee caps under, at and over the
  base fee, tips over the cap, creations, calldata, self-transfers and credits between senders. After
  every admit, the block so far must pass `deferred_tx_plan` + `check_sender_states`. After every
  refusal, the block plus the refused transaction must fail it, so the filter is exact and not only safe.
  The test also requires enough coverage: more than 2,000 admitted, more than 2,000 refused, and more
  than 200 gas-sum refusals.
- `three_170m_transfers_fit_two_per_block`: the filter takes two of three 170M transfers and the plan
  refuses all three ("exceeds its gas limit at tx 2"). A single 480M transfer is includable, and anything
  after it is not.

Four mutations of the filter are each caught:
- dropping the gas-limit sum check (admits past the limit);
- leaving gas out of the worst-case cost;
- ignoring earlier credits (over-strict);
- not advancing the nonce.

## 5. Declared-limit sum: leader, follower, import (`profile1_sum_gas_limit.rs`)

This test uses the real builder, the real `DeferredChecker::check` and the stock import.

**Leader.** With three 170M transfers pending, the leader builds two per block and puts the third in the
next block.

**Follower.** It refuses a three-transfer block from another client with "block 1 exceeds its gas limit
at tx 2" and withholds the Round-1 vote. The same block still imports (gasUsed 63,000), because nothing on
the import or commit path applies the sum rule.

**Exactly 480M.** A single transfer declaring 480M is accepted (the comparison is strict >). 480M plus one
21k transfer is refused.

**Two gaps** were reported to the coordinator:
1. A `Retry` verdict is never re-run, so the import-gated Round-1 vote can go out for a refused block.
   Ruled: fix on main.
2. The held commit vote is not gated by `refused_blocks`. Ruled: no change for now.

## 6. Delegated senders and in-block credits (pin = main)

These three files are unchanged between the pin and main: `deferred_check.rs`, `el/deferred.rs` and
`native_payload.rs`.

**Delegated sender.** Both the follower check and the builder filter read the sender as
`el::sender_state(account)`, taking `code_hash = account.bytecode_hash` (`el/deferred.rs:66-70`). The
builder gets it through `basic_account` (`native_payload.rs:221-222`). A 7702-delegated EOA has the
designator's hash there, so `check_sender_states` refuses it as "has code" (`deferred_check.rs`
EIP-3607 branch), and so does `IncludabilityFilter::admit`. Test:
`a_delegated_eoa_sender_is_refused_by_check_and_filter`.

**Credits.** Value the block pays a sender before its first transaction counts toward that sender's
balance in both the follower (`SenderPlan::credit`) and the filter. Value received after the sender's
first transaction does not count. gov5 HEAD 641d5153 does the same in `internal/deferred_includable.go`
(lines 107-112, 222-223 and 341-347), since 84ecf827 (2026-09-19). Test:
`current_behaviour_in_block_credit_funds_a_fresh_sender_to_flip_with_common_rule`, which covers fund-then-spend accepted, one wei
short refused, and spend-then-fund refused, by both the follower and the filter.

**Status of the credit rule.** It describes current behaviour only and is not the rule. Phase D section 16 (lines 453-454)
refuses a recipient spending what it received in the same block, and a crediting transfer can fail at execution. The
common includability rule (drafted by rs) will remove the credit, and the test will flip with it.
