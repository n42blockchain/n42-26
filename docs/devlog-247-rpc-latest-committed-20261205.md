# devlog-247: JSON-RPC `latest` = the consensus-committed head (PR-B, option 2)

Date: 2026-12-05. Branch `fix/rpc-latest-committed`. Numbered 247 (= highest on
main, 244, + 3) so it does not collide with the two branches in flight.

## Problem

Deviation D1: after a timeout, a leader whose LockedQC block B is certified but not
committed builds on B. `do_trigger_payload_build_on` sends a forkchoice update with
`head = B` and payload attributes, so B becomes reth's canonical head, and
therefore eth `latest`, before any CommitQC. With `--engine.persistence-threshold 0`
B is also written to disk. D2 follows from it: a later commit FCU that names an
ancestor of B takes reth's "already canonical" branch. That branch answers VALID
without applying safe/finalized and leaves B as the head.

## Design decisions

- **The first approach (PR-B as builder-direct, no FCU on an uncommitted parent) was
  dropped.** The builder-direct path (`build_on_sealed`) only builds on this node's
  own sealed blocks that are published in its output registry. It is behind
  `N42_BUILD_ON_OUTPUT`, `N42_LEADER_INSERT_EXECUTED` and `N42_PARALLEL_BUILD`, and it
  reads parent state through `state_by_block_hash`, which does not answer for a
  non-canonical block. For B from another leader it would not build at all. The
  coordinator ruled for option 2: an RPC-level rule, with no change to the EL build
  or import.
- **One resolver.** The orchestrator publishes `head_block_hash` at the only place it
  is set, `advance_execution_validated_head`: the block whose commit was finalized on
  the EL. It also publishes the start-up head. Publication goes to a
  `CommittedHeadHandle` (a `tokio::sync::watch`) in
  `n42-consensus-service::committed_head`. The RPC side's `CommittedTip::latest()`
  resolves the hash to a number through the provider and caches it. The number never
  moves back. Every RPC entry reads `latest` only through it.
- **Rewrite, do not re-implement.** A JSON-RPC middleware (`CommittedLatestLayer`,
  next to the CP1 layer) rewrites `latest`, `null` or an omitted block that defaults
  to latest into the committed number N before reth sees the request, as `cp1_rpc`
  does for `earliest`. Only `eth_blockNumber`, block numbers above N, and filters are
  answered by the layer itself.
- **Interpretation of (b)**, stated in the PR; the coordinator may correct it:
  - `pending`, `safe`, `finalized` and `earliest` keep their meaning, and requests by
    hash are unchanged.
  - A number above N answers as reth does for a block it does not have:
    - `null` for block/header/receipts/tx-by-block/uncle/`trace_block`/
      `trace_replayBlockTransactions`;
    - `[]` for `debug_getRawTransactions`;
    - -32001 "block not found: 0x.." for state reads and raw header/block/receipts;
    - -32000 "block 0x.. not found" for `debug_traceBlockByNumber` and
      `debug_traceCall`;
    - -32602 "request beyond head block" for `eth_feeHistory`.
  - Ranges are clamped:
    - `fromBlock`/`toBlock` given as `latest` or omitted become N;
    - a `toBlock` above N becomes N;
    - a `fromBlock` above N answers `[]`;
    - a range starting at `pending` is left alone.
- **Per-session consistency.** N is monotonic. A batch reads it once
  (`CommittedPinLayer`, outside the concurrent batch scheduler; the value travels to
  each call in the request extensions), so the calls of one batch never disagree.
- **Filters** cannot be fixed by rewriting: reth's filter cursor advances to its own
  head, B included. Log and block filters are therefore kept in the layer. Each poll
  reads `[cursor, N]`; log polls go through reth's `eth_getLogs`, and block polls read
  canonical hashes by number. Cursor semantics, the explicit-bound override and the
  5-minute TTL follow reth. Pending-transaction filters and unknown ids go to reth.
- **Subscriptions.** `eth_subscribe` is replaced (`replace_configured`) by a module
  that feeds `newHeads` and `logs` from the committed-head watch. When N moves from a
  to b, it emits each block a+1..=b once, in order, reading headers and logs through
  reth's own `eth` methods. Other kinds (`newPendingTransactions`, `syncing`,
  `transactionReceipts`) are subscribed on reth's module and piped through.
- **No committed head** (an observer, or the window before the orchestrator is built):
  everything passes through to reth.

## Implementation

- `crates/n42-consensus-service/src/committed_head.rs`: `CommittedHead {hash, view}`
  and `CommittedHeadHandle` (`publish` / `current` / `subscribe`).
- `orchestrator/mod.rs`: `ConsensusService::with_committed_head` and
  `publish_committed_head`. `consensus_loop.rs::advance_execution_validated_head`
  publishes right after `head_block_hash = hash`.
- `crates/n42-node/src/committed_rpc.rs`: `ChainLookup`/`ProviderChain`,
  `CommittedTip` (resolver, `install`, `pubsub_module`), `CommittedPinLayer`,
  `CommittedLatestLayer`, the method table (`block_param`), `clamp_range` and the
  filter table.
- `rpc_batch.rs::N42RpcMiddleware`: order `compat( pin( batches( committed( cp1 )))) `.
- `node.rs`: `N42Node::with_committed_tip`.
- `bin/n42-node/src/main.rs` (three small additions):
  - the handle, created unless observer mode;
  - `with_committed_tip` and `orchestrator.with_committed_head`;
  - `committed_tip.install(provider, reth eth methods, modules)` in
    `extend_rpc_modules`.

### Entries covered

- `eth_blockNumber`.
- Blocks and headers: `eth_getBlockByNumber`, `eth_getHeaderByNumber`,
  `eth_getBlockReceipts`, `eth_getBlockTransactionCountByNumber`,
  `eth_getUncleCountByBlockNumber`, `eth_getUncleByBlockNumberAndIndex`,
  `eth_getTransactionByBlockNumberAndIndex`,
  `eth_getRawTransactionByBlockNumberAndIndex`.
- State reads: `eth_getBalance`, `eth_getCode`, `eth_getStorageAt`,
  `eth_getTransactionCount`, `eth_call`, `eth_estimateGas`, `eth_createAccessList`,
  `eth_getProof`, `eth_getAccount`, `eth_getAccountInfo` (block required),
  `eth_simulateV1`, `eth_callMany` (state context), `eth_feeHistory` (newest block).
- Logs and filters: `eth_getLogs`, `eth_newFilter`, `eth_newBlockFilter`,
  `eth_getFilterChanges`, `eth_getFilterLogs`, `eth_uninstallFilter`.
- Subscriptions: `eth_subscribe` `newHeads` and `logs`.
- Debug and trace: `debug_getRawHeader`, `debug_getRawBlock`, `debug_getRawReceipts`,
  `debug_getRawTransactions`, `debug_traceBlockByNumber`, `debug_traceCall`,
  `debug_traceCallMany` (state context), `trace_block`,
  `trace_replayBlockTransactions`, `trace_call`, `trace_callMany`, `trace_filter`
  (range clamped like logs).

### Not covered, and why

- No block parameter; reth computes these from its own head:
  - `eth_gasPrice`, `eth_maxPriorityFeePerGas`, `eth_blobBaseFee`: fee oracle
    estimates.
  - `eth_syncing`: progress, not a block read.
- `pending`-based reads are unchanged by the ruling. reth builds its pending block on
  its own head, which may be B.
- Lookups by transaction or block hash (`eth_getTransactionByHash`,
  `eth_getTransactionReceipt`, `eth_getBlockByHash`, ...) are unchanged by the ruling.
  A transaction of B is found by hash, with `blockNumber` N+1.
- `n42_*` methods are not "latest" tag readers.
- The Gov5 compat normalization does not apply to subscription notifications. This was
  already true for reth's own `newHeads`.

## Problems met

- clippy `enum_variant_names` on `Beyond::BeyondHead`: renamed to `PastHead`.
- `Methods::subscribe` needs `ToRpcParams`, which a `serde_json::Value` is not; the
  tests pass a `Vec<Value>`.
- The orchestrator test drives the commit through the background import
  (`handle_commit_execution_timeout` → `import_done_rx` → `handle_import_done`). The
  pending block data alone does not finalize.

## Tests

- `n42-node` `committed_rpc::tests` (mock reth with EL head B = N+1, committed N = 10):
  - `latest_and_omitted_blocks_resolve_to_the_committed_head`;
  - `other_tags_hashes_and_committed_numbers_pass`;
  - `a_number_above_the_committed_head_answers_as_a_missing_block`;
  - `log_ranges_end_at_the_committed_head`;
  - `the_resolver_never_moves_back_and_passes_through_without_a_head`;
  - `every_entry_answers_at_the_committed_head_until_the_next_commit` (HTTP, through
    pin, the concurrent batch layer and the resolver; batch consistency; advance after
    the commit);
  - `without_a_committed_head_requests_pass_through`;
  - `filters_poll_up_to_the_committed_head` (a commit jumping three blocks);
  - `new_heads_follow_the_committed_head_only` (B never emitted; the same head
    republished is not re-emitted; a jump of three emits 12, 13, 14 once, in order;
    `logs` the same);
  - `other_subscriptions_are_reths`.
- `n42-consensus-service`:
  - `committed_head::tests::readers_see_each_change_once`;
  - `orchestrator::tests::rpc_committed_head_stays_below_an_uncommitted_locked_block`:
    lock on B, `head_block_hash` N, build: the mock EL records the FCU `head = B` (D1),
    and the published head stays N. After B's commit is finalized it names B.
- Needs a live node: reth's real answers for every table entry (the error codes and
  messages are taken from reth's `EthApiError`), real WebSocket subscriptions, and the
  provider lookup of the committed hash.

## Live smoke signals

- `n42::rpc` info "RPC latest held at the committed head; the execution head is ahead
  of it" (`latest`, `execution_head`, `held_back`), once per held-back EL head.
- Gauges `n42_rpc_committed_head_number` and `n42_rpc_latest_held_back_blocks` (> 0
  while B leads).
- Counters `n42_rpc_latest_held_back_total`, `n42_rpc_latest_resolved_total`,
  `n42_rpc_beyond_committed_total`, `n42_rpc_committed_head_unresolved_total` and
  `n42_rpc_committed_subscription_errors_total`.
- Start-up: `n42::rpc` info "JSON-RPC latest, logs ranges, filters and newHeads/logs
  subscriptions follow the committed head".

## Status and next steps

- [x] Resolver, middleware, filters, subscriptions, wiring, tests.
- [ ] Live mixed smoke: forced TC, then our member leads; sample `latest` densely.
- Open, outside this PR:
  - Cold start: closed after the merge with PR-A (see the last section), except the
    window between the RPC server start and the orchestrator's start.
  - D2's stalled safe/finalized tags on reth itself are unchanged.

## Merge with main after PR-A (#124) and #123

- Conflict: only in `DEVLOG.md` (both index lines kept: 246, then 247). `main.rs` and
  `orchestrator/mod.rs` merged cleanly. PR-A's `announce_startup_forkchoice_tags`,
  the fcu_tags high-water marks and their main.rs wiring are unchanged.
- The start-up head is no longer published at construction. After the journal replay,
  right before `announce_startup_forkchoice_tags`, `publish_startup_committed_head`
  publishes `startup_committed_head()`:
  - the execution head, when it is the last CommitQC's block, or the CommitQC's block
    descends from it by the fcu_tags links (the same check PR-A's announce uses), or
    no block is committed yet (genesis or CP1 start);
  - otherwise the CommitQC's block. The RPC resolver serves it once the provider
    resolves it and passes requests through until then;
  - nothing when there is neither.
  A restart whose reth head is a persisted, uncommitted B above N therefore answers
  `latest` = N. The window between the RPC server start and the orchestrator's start
  still passes through.
- Tests:
  - `orchestrator::tests::rpc_latest_starts_at_the_commit_qc_block_below_a_persisted_uncommitted_head`
    (head B → N; head N → N; head below N → that head; head of unknown lineage → N);
  - `committed_rpc::tests::a_restart_on_a_persisted_uncommitted_head_answers_the_committed_block`.

## Follow-up: the start-up window is closed (`fix/rpc-latest-startup-window`)

This is a follow-up requested by n42-b2 and does not gate anything. Before this change,
requests passed through from the moment the RPC server started until the orchestrator
published its start-up head. In that window, a restart on a persisted, uncommitted B
could answer `latest` = B.

- **The decision is explicit and observable.** `CommittedHeadHandle` now holds a
  `HeadState`:
  - `Undecided` at creation;
  - `PassThrough`, set by `pass_through()`;
  - `Committed(head)`, set by `publish()`.

  `is_decided()` and `state()` report it. A pass-through never replaces a published
  head, and the first publish ends a pass-through.
- **Start-up always decides.** `publish_startup_committed_head` publishes the start-up
  head (the rule from the PR-A merge). When there is none, it calls `pass_through()`.
  It runs after the journal replay and before the startup tags. It now runs on a
  halted node too, from that node's start-up state.
- **The resolver has three outcomes.** `CommittedTip::resolve_latest()` returns:
  - `Number(N)`;
  - `PassThrough`: no handle (observer), or the explicit decision;
  - `Unknown`: undecided, or a published head that the provider cannot resolve yet
    and no earlier head to fall back on.
- **Refused while `Unknown`.** These requests are refused:
  - every request the resolver would rewrite or answer. The check is
    `resolve(method, params, u64::MAX) != Pass`. It covers `latest`, `null` and
    omitted blocks that default to latest, EIP-1898 `latest`, `eth_blockNumber`, and
    open log ranges;
  - `eth_newFilter`, `eth_newBlockFilter`, `eth_getFilterChanges` and
    `eth_getFilterLogs`;
  - new `newHeads`/`logs` subscriptions.

  Numbers, hashes, `pending`, `safe`, `finalized`, `earliest`, closed log ranges,
  `eth_uninstallFilter` and other subscription kinds pass through as before. A batch is
  pinned to one outcome.
- **Error:** code -32002, message `resource unavailable: committed head not yet known,
  retry`, data `{"retryable": true}`. The code is EIP-1474's "resource unavailable".
  The repo has no gov5 or rs convention for this case (it uses -32001 for "not
  enabled" and -32010 for CP1 below-snapshot), so this choice is documented here and
  on `LATEST_UNAVAILABLE_CODE`.
- **Observability:**
  - counter `n42_rpc_latest_unavailable_total`;
  - `n42::rpc` info "JSON-RPC latest starts at the committed head", or "... no
    committed head at start; requests pass through until the first commit".
- **Remaining gap:** a restart on a persisted B never answers B through `latest`. B is
  still reachable by its number before the decision, because numbers pass through by
  the ruling.
- **Tests:**
  - `n42-node` `committed_rpc::tests`:
    - `before_the_startup_decision_latest_requests_are_refused_retryably`;
    - `after_an_explicit_pass_through_decision_requests_pass_through`;
    - `subscriptions_before_the_startup_decision_are_refused`;
    - `a_restart_on_a_persisted_uncommitted_head_answers_the_committed_block`, now
      refused before the publish.
  - `n42-consensus-service`:
    - `committed_head::tests::pass_through_is_an_explicit_decision`;
    - `orchestrator::tests::rpc_startup_without_a_head_decides_to_pass_through`.

## Follow-up: `latest` at a CP1 pivot (`fix/rpc-latest-cp1-pivot`)

- **Finding (mxv1):** after a CP1 bundle cold start at the pivot P = 162,
  `eth_getBlockByNumber("latest")` answered -32010 "block below the snapshot" for about
  33 s (lowestAvailableBlock 0xa3, stateFrom 0xa2, headersFrom 0x1). The cause:
  - `latest` resolves to the committed head P (#125);
  - the CP1 gate holds blocks, receipts and logs only from P+1.
- **Ruling (n42-b2):** never serve a fabricated or empty body.
  - Case 1: the datadir holds P's real block. Then serve it.
  - Case 2: it does not. Then keep -32010 for full-block requests, answer headers and
    state at P, and answer `eth_blockNumber` = P.
- **Which case a datadir from our `n42-init-snapshot` is in: case 2.**
  - The bundle format `n42-cp1-bundle/1` reads five data files (`cp1::DATA_FILES`).
    `block.rlp` is not one of them. gov5's bundle lists it in the manifest, and its
    sha256 is checked, but the init never decodes it.
  - The init stores P with `Default::default()` as its body (`insert_block`), and zero
    receipts. Each real header in `headersFrom..P` gets empty body indices so that
    reth's header RPC can read it.
  - These bodies are placeholders, not P's body. mxv1's `block.rlp` for P = 162 carries
    no transactions but 2 reward entries, and header P has a non-empty
    `withdrawalsRoot` (`ef2a81…`). The stored body has neither.
  - So the gate's Block/Logs bound at P+1 is not just conservative: it reflects that P's
    body is absent.
- **Behaviour at `latest = P`:** `eth_blockNumber` answers P; headers and state at
  `latest` answer at P; a block, its receipts or its logs at `latest` answer -32010.
  This was already the behaviour, and it is now pinned by a test across the full layer
  stack.
- **Gap closed: blocks by hash.**
  - The old gate let every request by hash pass, and assumed that nothing below P+1 was
    indexed by hash. That was wrong: the init indexes hash(`headersFrom..=P`).
  - So `eth_getBlockByHash(hash P)` and the other by-hash block reads (an ancestor's
    included) served the placeholder body. The same held for EIP-1898
    `{blockHash}` / hash-string block parameters, `eth_getLogs {blockHash}`, and state
    at an ancestor's hash, which read the filled-empty changesets.
  - New `cp1_rpc::SnapshotHashes`:
    - It is filled once in `extend_rpc_modules` from the provider
      (`canonical_hashes_range(headersFrom, P+1)`). It stays empty on a node synced
      from genesis.
    - The gate now resolves a known hash to its number and checks it like a request by
      number.
    - The by-hash block methods are gated as `Kind::Block`. `eth_getHeaderByHash` and
      state at hash(P) still pass.
- **Case 1, if wanted later:**
  - The init would decode `block.rlp` with `decode_profile1_block_rlp`, check it against
    hash(P), and store the real body.
  - The gate would then move the Block bound to P only for the body.
  - Receipts and logs at P would stay at P+1, because the bundle carries no receipts.
    `eth_getBlockReceipts` would need its own kind.
  - This changes the meaning of `n42_lowestAvailableBlock` (CP1 section 7), so it needs
    a rs-side ruling. It is not done here.
- **Not covered:** `eth_feeHistory`, and reth's gas price oracle, read P's placeholder
  body when their range includes P, without a gate. A `rewardPercentiles` answer at P is
  zeros. This is unchanged from before #125.
- **Tests:**
  - `committed_rpc::tests::a_cp1_start_answers_latest_at_the_pivot_without_its_body`
    (full layer stack, P = 10);
  - `cp1_rpc::tests::hashes_below_the_first_body_are_gated_by_their_numbers`;
  - `init_snapshot` `cp1_init_writes_a_datadir_the_node_starts_from` now also fills
    `SnapshotHashes` from the datadir it wrote.

### Second fix in the same PR: `safe` reached `latest` for about 1 ms

- **Finding:** in mxv1 m3's 100 ms tag sampler on 88eeb12, the sample at 05:47:01.038Z read
  latest = safe = finalized = 44. From the log:
  - .036981: "block committed" (height 45);
  - .038487: "RPC latest held at the committed head … latest=44 execution_head=45";
  - .038531: reth "Canonical chain committed number=45".

  The orchestrator published the committed head to the watch only after the finalize FCU
  returned (`advance_execution_validated_head`). But that FCU had already made 45 canonical
  and moved safe and finalized to 44. In between, safe was not ≤ latest − 1, which breaks
  E14.
- **Ruling (n42-b2):** publish before the FCU, and also keep a clamp as a second guard.
- **Order fix (`n42-consensus-service`):**
  - `publish_ahead_of_forkchoice(hash, view)` runs right before every forkchoice update
    that moves the tags to a committed block's ancestors:
    - finalize, sync and async (`consensus_loop` `finalize_committed_block`), and its
      eager-import retry;
    - background committed import (`background_import`, which gets the handle);
    - import FCU and its retry (`execution_bridge`);
    - H2-v4 catch-up (`mod.rs`) and range import.
  - It publishes only after start-up has decided, so the journal replay keeps #127's order.
    It never publishes below the validated head's view.
  - `advance_execution_validated_head` still publishes afterwards. That publish has the same
    hash, so it is a no-op for the resolver.
- **Why this holds by construction:**
  - The resolver (`CommittedTip::resolve_latest`) now moves `latest` to a published hash only
    once reth holds that hash as canonical (`hash_of(number_of(hash)) == hash`). Before
    then, `latest` stays at the previous number, so a published-but-not-canonical head never
    names a block that reth's by-number reads cannot serve.
  - Within one FCU, reth makes the head canonical first (`apply_chain_update` →
    `on_canonical_chain_update`) and moves safe and finalized afterwards
    (`ensure_consistent_forkchoice_state`).
- **Clamp (`n42-node` `committed_rpc`):**
  - While `latest` is held at the committed head N, `safe` and `finalized` block parameters
    are rewritten to `min(reth's tag, N − 1)`. At N = 0 all three are 0.
  - This covers a block parameter as a string or EIP-1898 object, call-bundle state contexts,
    and `eth_getLogs` / `trace_filter` bounds.
  - It also covers the remaining window in which one request reads `latest` just before
    the FCU lands and the next reads `safe` just after.
  - reth's tags are read only when a request names one of them. Counter:
    `n42_rpc_tag_capped_total{tag}`.
  - The snapshot pivot is treated like genesis (coordinator correction, under PR-A #124 as
    accepted by n42-b2 and rs):
    - after a bundle start, safe = finalized = P from the first RPC answer; mxv1's Q5
      acceptance checked 162/162;
    - P − 1 has no state (stateFrom = P), so a safe-tagged state query at P − 1 would
      answer -32010;
    - so while N = P, the lowest state block, latest = safe = finalized = P and the clamp
      does not apply;
    - once N > P, the clamp applies, and safe = N − 1 ≥ P;
    - the node passes P with `CommittedTip::set_snapshot_pivot`, taken from the CP1 anchor
      record.
- **Tests:**
  - `n42-consensus-service`:
    - `orchestrator::tests::rpc_latest_is_published_before_the_forkchoice_moves_safe`: the
      mock EL reads the watch as each FCU arrives, on the sync finalize, async finalize and
      background-import paths. Removing the finalize publish or the background-import
      publish fails it.
    - `publishing_ahead_of_a_forkchoice_waits_for_the_startup_decision`.
  - `n42-node` `committed_rpc::tests`:
    - `an_out_of_order_forkchoice_never_lifts_safe_to_latest` (forced: reth's tags at N while
      the committed head is N; this includes a batch reading 10/9/9);
    - `at_genesis_every_tag_is_block_zero`;
    - `a_head_published_ahead_of_its_forkchoice_waits_for_reth`;
    - `safe_and_finalized_are_answered_at_most_one_below_latest`.
    - `a_cp1_start_answers_latest_at_the_pivot_without_its_body` now also checks:
      - at N = P, the safe and finalized header and state answer P;
      - at N = P + 1, after an out-of-order FCU has put reth's tags at P + 1, they
        answer P.
