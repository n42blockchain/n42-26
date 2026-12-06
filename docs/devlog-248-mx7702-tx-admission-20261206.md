# devlog-248: mx7702 — transaction admission audit and two fixes (2026-12-06)

Preparation for the three-client acceptance round "mx7702" (EIP-7702 in-flight
transaction behaviour; `RESEARCH_ABSORPTION_20261204.md` section 2). A Dec 2026
paper found clients that return a hash for a delegated account's second
transaction although that transaction never entered any pool. Pass criterion:
no client returns a hash for a transaction that is in no pool and was not
forwarded, and no transaction ends with a hash, outside progress, with no
visible reason.

The in-flight limit itself (reth: one in-flight transaction for a delegated or
authorization-pending sender, `InflightTxLimitReached` /
`OutOfOrderTxFromDelegated`) is a cross-client rule and is not changed.

The full audit, with file:line for every claim, is kept outside the repository
(`/data/n42-build/mx7702/n42-26-audit.md`). This entry records its summary
and the two fixes that came out of it.

## Audit summary

- n42-26 serves reth's `EthApi` for `eth_sendRawTransaction`: the middleware
  stack (gov5 compat, committed pin/latest, concurrent batches, CP1) passes the
  method through. reth returns the hash only after validation and insertion
  into the local pool, pending or parked (queued/basefee). A pool refusal is
  returned as the error.
- Propagation happens after the answer, asynchronously and best effort:
  pending listener → `TxPoolBridge` → orchestrator buffer → gov5
  `transaction_v2` gossip on Profile 1, or `/n42/tx-forward/1` to the leader
  elsewhere. Its outcome is never reported to the client.
- Second transaction from one sender (code -32000, no `data`):
  - plain account: hash;
  - delegated account: "in-flight transaction limit reached for delegated
    accounts", or "gapped-nonce tx from delegated accounts" on a node that
    has not seen the first;
  - authorization pending (type-4 for the sender pooled): the same, except
    on a node that has not seen the type-4, which treats the sender as plain
    and returns a hash (B3 below);
  - a type-4 whose authority has two or more pooled transactions: "authority
    already reserved".
- A refused transaction is stored nowhere: after the first commits it must be
  resent. A resend of a pooled transaction answers "already known" and is not
  re-propagated; of an included one, "nonce too low: next nonce X, tx nonce Y".
- States: pooled = `eth_getTransactionByHash` with `blockNumber` null or
  `txpool_content` (needs `--http.api ...,txpool`); included = receipt with
  `blockNumber <= eth_blockNumber` (by-hash lookups are not clamped to the
  committed head, devlog-247); safe/finalized from the tags (Profile 1:
  safe = N−1).

Findings:

- **B1** `--rpc.forwarder` (reth CLI, accepted by n42-node) makes reth return
  the forwarder's hash and discard the local admission result — the paper's
  failure class, and the one rs has. Fixed in PR `fix/refuse-rpc-forwarder`.
- **B2** `TxPoolBridge` marked every network transaction as recently imported
  before the pool decided, and never unmarked a refused one. A later local
  submission of the same transaction was admitted (hash returned) but its
  pending event was suppressed as an echo, so it was never propagated. Fixed
  here.
- **B3/B4** a transaction admitted on a node can be refused by every other
  pool (B3: authorization-pending state differs per pool) or lost on the way
  (B4: full channels, gossip publish failure, forward failure, the leader
  refusing forwards from non-validators). It then stays only in the
  receiving node's pool, and a node that never leads never mines it. Whether
  and how to rebroadcast stuck local transactions is a design question for the
  coordinator; not implemented.

## B2 fix: unmark refused network transactions (`fix/tx-bridge-mark-imported-on-accept`)

Design: keep the mark before the import (the pending event of an accepted
import must never be taken for a local transaction), and unmark each hash
whose import result is an error other than `AlreadyImported`. Alternatives:
marking only after the import would also work today (the bridge is one task,
so pending events are handled after `handle_network_transactions` returns),
but it relies on that ordering; the coordinator asked to keep the early mark.

Implementation (`crates/n42-node/src/tx_bridge.rs`):

- The dedup ring is now `RecentHashes`: a queue of `(hash, seq)` and a map of
  live hashes to the sequence number of their live entry. `unmark` removes the
  map entry in O(1); the stale queue entry stays until it reaches the front,
  where it is recognized by its sequence number, so the eviction of a stale
  entry never removes a later re-mark of the same hash. The queue stays
  bounded by the capacity (10,000). The previous `VecDeque` + `HashSet` pair
  could not unmark without an O(n) queue scan or a desync.
- `on_import_refused` unmarks, counts `n42_tx_import_refused_total{reason}`
  (`eip7702_inflight_limit`, `eip7702_gapped_nonce`,
  `eip7702_authority_reserved`, `eip7702_other`, `other`; "already known" is
  not a refusal), and logs EIP-7702 refusals at info, at most one line per
  second (with the count not logged since); other refusals stay at debug.
- The pending-event branch of the run loop moved into
  `handle_pending_transaction`, unchanged, so tests drive it directly.

Tests: the ring tests now run on `RecentHashes` (basic, eviction, double
insert, eviction cycle, FIFO order) plus unmark/re-mark across a stale entry
and a 1,000-step mark/unmark/re-mark run checking consistency after every
step. Bridge tests over a real reth `Pool` with a validator that reports every
sender as delegated:

- a delegated sender's second transaction from the network is refused
  (in-flight limit), unmarked and counted; after the first commits, the same
  transaction submitted locally is admitted and broadcast (fails without the
  fix);
- an accepted network transaction is not echoed, while a local one is;
- in a batch, only the refused hash is unmarked.

## B1 fix: refuse `--rpc.forwarder` (`fix/refuse-rpc-forwarder`)

See that PR. n42-node exits before the node starts when `--rpc.forwarder` is
given: n42 propagates transactions itself, and reth's forwarder path answers
with the forwarder's hash whatever the local pool decided.

## Status

- [x] Audit; offline tool for the round (outside the repository).
- [x] B2 fix and tests.
- [x] B1 fix and tests (separate PR).
- [ ] B3/B4: rebroadcast of stuck local transactions — design, coordinator.
- [ ] The acceptance run itself.
