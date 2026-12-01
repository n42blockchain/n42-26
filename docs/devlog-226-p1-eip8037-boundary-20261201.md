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
