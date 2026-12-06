# devlog-252: 22nd reth patch — Profile-1 log filters gate block N by header N+1's bloom (2026-12-06)

Depends on PR #134 (21st patch, `reth-sealed-header-stored-hash`); this
branch starts from its head `7f33eda1` and is rebased onto main once #134
merges.

## Problem

Deferred execution (A10/AM25): Profile-1 header N carries block N-1's
execution result, `logsBloom` included. The field is spec-correct and gov5
and n42-rs serve the same value. reth stored and served it unchanged, and its
log filters skipped block N when `filter.matches_bloom(header_N.logs_bloom)`
failed, then read block N's own receipts. Address and topic filters therefore
found block N's logs only if block N-1 happened to set the same bloom bits:
silent false negatives in `eth_getLogs` (ranges and `blockHash`), filter polls
(`eth_newFilter` + `eth_getFilterChanges`/`eth_getFilterLogs`), reth's `logs`
subscription and n42's committed-head `logs` subscription (which polls
`eth_getLogs [N,N]`). No wrong logs were returned, because each log is
matched again. The analysis (file:line, devnet table) is kept outside the
repository (`/data/n42-build/audit-notes/devnet/p1-logs-bloom-n42-26.md`).

## Rule (approved by the coordinator)

- Profile 1 only. Block N's logs are gated by header N+1's bloom.
- When N+1 is absent or is not N's canonical child (the tip, a reorg race),
  N's receipts are read without a bloom gate.
- Ranges read headers `from..=to+1`; `blockHash` queries look up N+1 by
  number; filters and subscriptions follow the same rule.
- The header field and the stored bloom are unchanged. Native chains are
  unchanged.

## Design

- One switch: `EthApiSettings::deferred_logs_bloom` (reth
  `rpc-eth-types/src/settings.rs`), set by `EthApiBuilder::deferred_logs_bloom`
  and off by default. `EthApiTypes::eth_api_settings()` already exposes the
  settings to every helper, so `EthFilter` (generic over its `Eth`) and the
  `EthSubscriptions::log_stream` default method read the flag without a new
  trait method, and both paths share one switch.
- n42-node sets it in `N42EthApiBuilder::build_eth_api` from
  `n42_node::native_rpc::deferred_logs_bloom(genesis)`, which is
  `n42_chainspec::profile1::genesis_declares_profile` (the same test that
  installs the Profile-1 header gate).
- Alternatives considered:
  - A field on `EthFilterConfig`: `EthHandlers::bootstrap` builds the filter
    from `RpcServerArgs`, which n42-node does not control, and the pubsub path
    would need a second switch.
  - Replacing the `eth` filter methods in `extend_rpc_modules` with an
    n42-built `EthFilter`: the committed-head subscription and the auth
    server's `EngineEthApi` keep reth's own instance, so some paths would
    stay wrong.
  - A process-wide flag: tests of native and Profile-1 chains share a process.
  - Dropping the gate entirely on Profile 1: correct, but a wide range then
    reads every block's receipts.
  - Rewriting the stored bloom: changes the Profile-1 hash input; not allowed.

## The patch (`patches/reth-p1-logs-bloom.patch`, reth `1243a618` on `ef6a5f48`)

- `rpc/rpc/src/eth/filter.rs`
  - `get_logs_in_block_range_inner`: with the flag each window reads headers
    `from..=to+1`. Header N is gated by the next header if it is N+1, else not
    gated, and the extra header is not scanned itself. N's hash is still the
    child's `parent_hash`, so the receipts read are those of the block the
    gate came from; without a child the stored hash is read, as in patch 21.
  - `logs_for_filter` (`blockHash`): `header_by_number(N+1)` gates N only if
    its `parent_hash` is N's hash. A non-canonical N, or a canonical N+1 that is
    not its child, is read without a gate.
- `rpc/rpc-eth-types/src/logs_utils.rs`:
  `matching_block_logs_with_tx_hashes_and_bloom(.., bloom: Option<Bloom>)`.
  The old function delegates with the header's own bloom.
- `rpc/rpc-eth-api/src/helpers/subscriptions.rs` `log_stream`: with the flag,
  block N of a canonical update is gated by the next block of the same update
  if that block is N's child. Otherwise it is not gated. A block announced
  alone is the tip, so it is read without a gate.
- `rpc/rpc/src/eth/builder.rs` and `rpc-eth-types/src/settings.rs`: the
  setting and the builder setter; `core.rs` `test_eth_api_settings` covers
  it.
- With the flag off every path takes its previous branch. All 151 `reth-rpc`,
  68 `reth-rpc-eth-types` and 8 `reth-rpc-eth-api` unit tests pass unchanged.

Why a canonical child's bloom is trustworthy: the engine's QMDB state-root job
checks the five carried fields of every imported block against this node's
own result for the parent (the deferred check, refused as
`N42_DEFERRED_MISMATCH`), so any valid
child of N, including a reorged sibling, carries N's bloom.

## Tests

- reth `reth-rpc` `eth::filter::tests`:
  - `deferred_logs_bloom_gates_block_n_by_header_n_plus_one`: a
    `MockEthProvider` chain 0..=5 whose header N holds block N-1's bloom,
    with logs in blocks 1, 3 and 5 (the head). Covers [1,1], [2,2], [0,2],
    [0,5], blockHash(1), the head with no N+1 by range and hash, [4,4] for
    block 3's emitter (negative), and a topic filter. With the flag off the
    same queries miss (the native gate, unchanged), and unfiltered results
    are equal either way.
  - `deferred_logs_bloom_never_gates_by_a_header_that_is_not_the_child`:
    header 2 does not name block 1 as its parent and has an empty bloom;
    block 1 by hash is still found.
  - `eth::core::tests::test_eth_api_settings` extended with the setting.
- n42-node `tests/profile1_logs_bloom.rs`
  (`profile1_log_filters_gate_block_n_by_header_n_plus_one`). It replaces the
  untracked reproduction, which copied all of `profile1_import.rs`: only the
  helpers it needs are kept. A 300-block Profile-1 chain is produced, sealed
  and validated through reth's engine with N42's consensus, engine validator
  and QMDB strategy. Each block is made canonical and announced on the
  canonical-state channel. Blocks 1-270 are then persisted and 271-300 stay
  in memory. Traffic: four emitter contracts (LOG2, six topic0 and three
  topic1 values), EIP-7708 transfer logs, calls without logs, and about a
  fifth of the blocks empty; ten more emitters each log in one block only.
  The RPC is reth's `EthApi` (N42 converter, flag from
  `deferred_logs_bloom(genesis)`), `EthFilter` and `EthPubSub`, plus an
  ungated copy, plus n42's `CommittedTip::pubsub_module` over the same
  methods.
  - Address and topic0 filters over [K,K], [K+1,K+1] and [K-1,K+1], and
    blockHash(K), for K = 100 (6 checks + 2). An EIP-7708 log at K by hash.
  - K = head: range, hash and `fromBlock` only.
  - Negative: block K-1's emitter and topic are not reported for K, by range
    or hash.
  - Filter polls: `eth_newFilter` at head 199; `eth_getFilterChanges` at 199
    (empty), at 200 (the log, with 200 the tip), at 201 (empty). A filter
    with `fromBlock` 199 read at 201 by `eth_getFilterLogs` and
    `eth_getFilterChanges` returns the log (gated by header 201).
  - reth `logs` subscription: block 150 announced together with its child
    (gated by it) and block 160 announced alone. Each log is delivered once,
    while the ungated subscription misses both.
  - Committed-head `logs` subscription: the committed head is 170 while
    reth's canonical head is the uncommitted 171, and later it is 180 at the
    tip. Each log is delivered once, under its stored hash.
  - Reorg: with block 251 canonical in memory (not persisted), [250,250]
    finds block 250's log. Block 251 is replaced by a sibling with other
    transactions (`NewCanonicalChain::Reorg`); [250,250] and [250,251] still
    find it, and block 251 holds only the sibling's log.
  - Across the database/memory boundary: [240,275].
  - The stored-bloom shift itself: for every block, header N+1's
    `logsBloom` equals the OR of block N's receipt blooms.
  - DIFFERENTIAL: 800 random filters (0-2 of 7 addresses, 0-2 of 7 topic0,
    0-1 of 3 topic1; at least one criterion). Each runs over a random range of
    up to 40 blocks, a single block, the last 0-5 blocks up to the head, the
    whole chain [0,300], or a random `blockHash`. Every result equals a
    no-bloom scan of the receipts (`eth_getBlockReceipts`). Size: 301 blocks
    (223 with logs, 463 logs), 6429 logs expected and found. The ungated
    module gets 380 of the 800 queries wrong, which shows the check detects
    the bug.
  - The switch is on for the Profile-1 genesis and off for a plain genesis.
- Native chains: the flag is off (`deferred_logs_bloom` false for a genesis
  without `n42Profile`), every reth path takes its unchanged branch, and the
  existing reth filter tests (bloom-gated ranges, non-consecutive headers,
  log limits) pass unchanged.

## Series bookkeeping

`reth-source.lock` (adapted `1243a618`, 22nd entry),
`scripts/apply-reth-patches.sh` (name and adapted default),
`scripts/test_apply_reth_patches.py`, the project guide, `README.md` and the
DEVLOG line of devlog-186 move to 22 patches. The series applied to a clean
`b9abbcc` checkout gives the adapted tree (`3097ec27`), and
`check-reth-source.sh` passes on both.

## Status and next steps

- [x] reth patch 22, lock, applier, docs
- [x] reth unit tests, n42-node Profile-1 filter test with the differential check
- [ ] Devnet: repeat the analysis table on chain 4350 after deployment
  (expected 1/0/1 for address [K,K]/[K+1,K+1]/[K-1,K+1] on n42-26)
- [ ] gov5 and n42-rs need the same rule on their own non-indexed paths
  (outside this repository)
