# devlog-285: trusted ingest files against the real state nonce (pool wedge fix, 2026-12-16)

## Problem
`DirectPoolIngest::add_prevalidated` filed every ingest transaction as `Valid { state_nonce: tx nonce, balance: U256::MAX }`. For reth's pool that means "no nonce gap", so every transaction was filed as pending.

Suppose a sender's lower nonce is refused at insert: the pool is full and the new transaction is its worst, so `pool/mod.rs:746` returns `DiscardedOnInsert`. That sender's later nonces still go to pending, with a hole below them. No block ever touches the sender, so reth never re-evaluates them. Every build skips them as nonce-too-high, and pending transactions do not age out, so the pool wedges (perf note POOL-WEDGE-NOTE-20261215).

## Decision
Ingest reads each sender's nonce from the latest canonical state, once per distinct sender per batch, and files the transaction against that nonce. The balance stays `U256::MAX`: trusted ingest still skips the balance check.

Reth then files a transaction as RPC would (`txpool.rs:2138-2165`, `ancestor(nonce, state_nonce)`):
- the next nonce, or contiguous with the pool's copies → pending;
- above a hole → queued, where the queued limits and queued lifetime clear it;
- below the state nonce → refused by ingest before reth (`insert_tx` asserts `state_nonce <= nonce`).

The design was approved by the coordinator with three conditions; each is answered below.

1. **What reth does to a sender's higher nonces when it discards one below them.**
   - A pooled transaction discarded at the limit takes its descendants with it: `TxPool::discard_worst` (`txpool.rs:1297`) calls `remove_descendants` (`txpool.rs:1339`, body at `:1229`). No gapped successor stays pending.
   - The wedge came from the other case: a lower nonce refused at insert, followed by the old filing of its successors.
   - With the real nonce, those successors go to queued.
   - No second part is needed. Both cases are tested with no block touching the sender.
2. **Deferred execution, depth 1 (Profile 1).** `provider.latest()` is the latest *executed* canonical state, which can trail the committed head by one block.
   - A transaction whose predecessor is still in the pool (its block is committed but not executed, so the state nonce still names the predecessor) is filed pending, contiguous with the pool's copy.
   - Once the block executes, reth's canonical update removes the predecessor and promotes the rest, as for RPC.
   - The read can only be stale-low: nonces never go down.
3. **No change without an ingest port.** `StateNoncePool` is built only inside `if N42_INGEST_PORT || N42_INJECT_PORT` (`bin/n42-node/src/main.rs:5148-5152`). The pin's n7 launcher sets neither.

A read error refuses the whole batch: every transaction is answered `Error`, none is filed. The error is counted in `n42_ingest_state_nonce_errors_total` and `pool_errors`, and logged as an ERROR at most once a minute.

## Implementation (crates/n42-node/src/ingest.rs)
- `StateNonces` trait: implemented for every `StateProviderFactory` with `latest()` plus `account_nonce`; a missing account is nonce 0.
- `PrevalidatedPool` trait: `add_prevalidated_with_nonces(txs, &HashMap<Address, u64>)`, implemented for the reth `Pool`. A sender missing from the map gets `Error`; a nonce below the state nonce gets `NonceNotConsistent`.
- `StateNoncePool<P, N>`: wraps both and implements `DirectPoolIngest`. `run_ingest_server` is unchanged.
- main.rs passes `StateNoncePool::new(full_node.pool, full_node.provider)`.
- Unchanged: upfront-cost refusal, Profile-1 admission refusal, `propagate: false`, origin External, the high-water gate and the credit logic. The frame-queue path files nothing, so it is untouched.

## Tests (crates/n42-node/tests/ingest_state_nonce.rs)
The pool's pending limit is 4.
- `a_transaction_above_a_refused_nonce_is_queued_not_pending`:
  - A0 is refused at insert; A1..A3 go to queued; B's run stays pending.
  - Negative control: the old filing leaves A1..A3 pending above the hole.
  - A resent A0 promotes the run, which stays contiguous from A0.
- `a_discard_takes_the_senders_higher_nonces_with_it`: A's pending run never has a hole after a discard.
- `a_successor_of_a_pooled_transaction_is_pending_while_state_trails`: condition 2; a nonce below the state nonce is refused.
- `an_unreadable_state_refuses_the_batch`: nothing is filed.

`upfront_cost_overflow` and `profile1_admission` now call `add_prevalidated_with_nonces` with state nonce 0.

## Status and next
- Done: the code, 4 new tests, the two existing tests passing, ingest lib tests (13) passing, clippy clean.
- The cost per batch (one state read per distinct sender) is measured on the perf side. No number moves to main.
