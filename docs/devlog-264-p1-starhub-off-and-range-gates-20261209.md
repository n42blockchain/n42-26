# Devlog 264: Profile 1 mobile hub off switch; snapshot gate for filter and trace ranges (2026-12-09)

Two operator-facing follow-ups from the chain-94 cutover preparation. Neither is in the cutover pin 104df49c.

## 1. `N42_STARHUB_PORT=0` switches the mobile hub off (Profile 1)

### Problem
Every node started the mobile StarHub and bound a QUIC socket on `N42_LISTEN_IP:N42_STARHUB_PORT`. A Profile-1
validator has no phones, and the 7-validator cutover manual had to tell operators to firewall the port.

### Decision
- The switch is the existing variable with the value 0, not a new name: it is already on the Profile-1
  environment allowlist (V14-4), so launchers and the allowlist need no new entry.
- It applies to Profile 1 only (`starhub_disabled(profile1_node, port)` in `bin/n42-node/src/main.rs`). On the
  other product lines port 0 keeps its old meaning (a port chosen by the OS).
- Considered and dropped: a new `N42_STARHUB_DISABLE`. It needs an allowlist entry and leaves two variables that
  can contradict each other.
- The default (variable unset: port 9443) is unchanged.

### Implementation
- `ShardedStarHub::disabled()` (`crates/n42-network/src/mobile/sharded_hub.rs`) returns a handle and an event
  receiver without creating a shard: no `StarHub`, no certificate, no socket, nothing to run.
- The handle has no shard, so `active_sessions()` is 0 and every send is a no-op that returns `Ok`.
- The handle holds the event sender. The mobile bridge's `hub_event_rx.recv()` therefore waits and never sees a
  closed channel; the channel closes when the last handle is dropped.
- With the hub off, `n42-starhub` is not spawned. The mobile bridge, the packet loop (it skips a block when there
  are no sessions) and the reward tasks start as before and stay idle.
- Log line: `mobile StarHub disabled (N42_STARHUB_PORT=0): no listener bound`.

### Tests
- `a_disabled_hub_has_no_shard_and_its_handle_is_a_no_op`, `an_enabled_hub_is_not_reported_as_disabled` (n42-network).
- `port_zero_switches_the_hub_off_on_profile1_only` (n42-node binary).
- Node check on a Profile-1 genesis: see "Node check" below.

## 2. Range methods below the snapshot answer -32010

### Problem
On a node started from a CP1 bundle, the gate of CP1 section 7 (`crates/n42-node/src/cp1_rpc.rs`) refused single
blocks and `eth_getLogs` ranges below the snapshot, but two range methods passed:
- `trace_filter` with a range below the first body read reth's placeholder blocks and returned an empty or
  partial list with no error;
- `eth_newFilter` on a node that serves reth's filters directly (no committed head: an observer) installed a
  filter whose range could only be answered in part.

### Change
- `eth_newFilter` is gated like `eth_getLogs`: `fromBlock`, `toBlock` and `blockHash`, with `earliest` mapped to
  the first block with a body. On a node without a committed head a filter that could only return part of its
  range is refused when it is installed.
- `trace_filter` is gated by `fromBlock` and `toBlock` (new `Kind::Traces`; lowest block = the first block with a
  body). The ends are plain quantities, read as the server reads them (section 3). Block 0 is refused:
  genesis is stored, but there is no gap-free range from it. An omitted end is `latest` and passes.
- Both answer `-32010 "block below the snapshot"` with the usual `data`.

### With a committed head
The committed-head layer keeps log filters itself and sits outside the CP1 layer, so `eth_newFilter` does not
reach the gate there. The filter is installed, and `eth_getFilterLogs` / `eth_getFilterChanges` answer `-32010`
when the stored range starts below the snapshot, because the layer reads the filter through `eth_getLogs`, which
is gated. For a request the gate reads (section 3) the answer is an error, not a partial list. Refusing at
install there would need the committed layer to know the snapshot bounds; not done. Such a filter fails on every
read; reth would serve its new blocks.

### Not gated (listed, not hacked)
- `eth_feeHistory`: its range is `newestBlock - blockCount + 1 ..= newestBlock` and can reach below the first real
  header, where it would read placeholder headers. Gating it needs the resolved `newestBlock` and the count; left
  for a follow-up.
- `eth_subscribe` `logs`: fed from the committed head, new blocks only.
- Filters read by id (`eth_getFilterLogs`, `eth_getFilterChanges`): no range in the request; covered at install
  or through `eth_getLogs` as described above.
- Native-snapshot (non-CP1) nodes have no such gate at all (devlog 262).
- IPC: reth applies `rpc_middleware` to HTTP and WS only, so no layer of this stack (pin, committed head, CP1
  gate) sees an IPC request. Local access only; pre-existing.
- `trace_filter` with only `blockHash`, on a CP1 node without a committed head (an observer): reth 2.11 ignores
  the hash and traces `latest`. The gate refuses a hash of a block below the first body, but while reth's
  `latest` is still the pivot H the answer is an empty list from H's placeholder body, not `-32010`. The window
  closes when H + 1 arrives. With a committed head this is closed (section 5).
- Methods outside the `gated()` table (for example `eth_getTransactionByHash`, `eth_getTransactionReceipt`,
  `debug_traceTransaction`, `trace_transaction`, `eth_callMany`, `eth_simulateV1`) are forwarded as before.

### Tests
- `a_log_filter_is_refused_when_it_is_installed`, `a_trace_filter_range_below_the_first_body_is_refused`
  (`cp1_rpc/tests.rs`).
- `a_cp1_start_answers_latest_at_the_pivot_without_its_body` (the node's middleware order) now also reads a
  filter installed below the snapshot and calls `trace_filter` there.

## 3. Review of 231d8bc0: the gate reads what the server reads

Review: `/data/n42-build/audit-notes/n42-26-pr155-review-231d8bc0.md`. The hub half held; the gate half held for
canonical requests only. Fixed in the same PR.

### M1: spellings
The gate compared tags case-sensitively and parsed quantities with `from_str_radix`. The server accepts more:
`0X5`, `Earliest`, a quantity padded with zeros to 64 digits (which the gate took for an unknown hash), and for
`trace_filter` (ruint) `0x_5`, `0o5`, `0b101`, `5_`. Each passed the gate and named block 5. The first three also
passed the `eth_getLogs` gate before this PR.

- Decision: the gate no longer has a parser of its own. It deserialises with the server's types:
  `alloy_rpc_types_eth::Filter` for `eth_getLogs` / `eth_newFilter`, `alloy_rpc_types_trace::filter::TraceFilter`
  for `trace_filter`, `BlockNumberOrTag` and `BlockId` for single block parameters, `B256` for by-hash methods.
  Whatever spelling the server reads, the CP1 gate reads the same number. (At ac3dec99 this did not hold for the
  committed-head layer in front of it, which kept its own parser; see section 4, N2.)
- Considered and dropped: normalising the string (lower-case, strip `_`) before the old parser. It would be a
  second copy of alloy's and ruint's rules and would drift with them.
- The gate does not know whether a method takes a `BlockNumberOrTag` or a `BlockId`, and a zero-padded 66-character
  string is a number for the first and a hash for the second. It is checked both ways (`readings()`).
- A gated request whose block or filter the gate cannot read is answered `-32602` (invalid params) and not
  forwarded: a block or filter the server's types reject, a block of the wrong JSON type. Before, these passed
  for the method to reject. (At ac3dec99 one path still forwarded unread requests: parameters that do not parse
  as a whole; see section 4, N1.) An
  explicit `null` block and an omitted trailing block are still `latest` and pass.
- `trace_filter` with `"fromBlock": "earliest"` was passed for reth to reject; it is now `-32602` from the gate.

### M2: named parameters
jsonrpsee decodes object params by name, and both layers read params by position only, so
`{"params": {"filter": {"fromBlock": "0x5"}}}` passed both.

- Decision: refuse, not map. The CP1 gate answers `-32602` to non-empty object params on a gated method. The
  committed-head layer answers `-32602` to them on every method it resolves (`reads_latest`), once a head is known
  or while the start-up decision is pending; there the hole was not a snapshot matter only: a named request read
  the execution layer's `latest`, and a named `eth_newFilter` was installed in reth's store instead of the layer's.
- Considered and dropped: mapping by reth's argument names. The names are Rust identifiers of a dependency
  (`filter`, `block_number`, ...), not an API, and no client of ours sends named params.
- Not changed: a pass-through node that is not a CP1 node (no committed head, genesis-synced) still forwards named
  params; neither layer changes anything for it.

### M3: a filter installed at the pivot lost its first window
`eth_newFilter [{}]` at head = H stored `next = H`. The first poll after H+1..H+3 asked for `fromBlock = H`, was
refused, and `next` had already moved to H+4.

- Fix: the committed tip knows the pivot; a log filter without a range of its own starts at
  `max(head, H + 1)`. Its first poll at head = H is empty, and H+1 onward is delivered once.
- A filter with its own `fromBlock` or `blockHash` keeps `next = head`: it is read at its own range, and refused
  there when that range is below the snapshot. Block filters are unchanged (H's hash is real).

### L1: an unparsable `N42_STARHUB_PORT`
`env_parse(..).unwrap_or(9443)` turned `off`, `"0 "` or `-0` into a listener on 9443. `starhub_port()` now stops a
Profile-1 node with the value in the error. Unset is still 9443; the other product lines keep the fallback.

### Tests added
- `the_spellings_the_server_accepts_are_gated` (every M1 row, both log methods, `trace_filter`, single block
  parameters, unreadable blocks), `named_parameters_are_refused_on_gated_methods` (`cp1_rpc/tests.rs`).
- `a_cp1_start_answers_latest_at_the_pivot_without_its_body`: M1 and M2 through the node's middleware order, and
  the M3 filter (empty at H, then H+1, then H+2).
- `a_cp1_observer_refuses_a_filter_below_the_snapshot_at_install`: `eth_newFilter` and `trace_filter` through the
  stack on a node without a committed head (review L4); a held range is forwarded.
- `an_unreadable_port_stops_a_profile1_node` (n42-node binary).
- Not covered by a test: the `main()` wiring of the hub switch (review L2); the node check below is its evidence
  and was made on 231d8bc0, not repeated after these fixes.

## 4. Second review (ac3dec99): the remaining unread paths

Review: `/data/n42-build/audit-notes/n42-26-pr155-review-ac3dec99.md`. M1 to M3, L1 and L5 confirmed; two medium
findings on paths older than this PR, fixed in the same PR.

### N1: parameters that do not parse as a whole
Both layers parsed the whole params array into `serde_json::Value` and forwarded the request when that failed.
The server reads the declared parameters one at a time and never looks past them, and the request envelope
checks syntax only. So `eth_getLogs [{"fromBlock":"0x5"}, 1e999]` (a number no `f64` holds) or a trailing lone
surrogate `"\ud800"` turned both gates off and was served.

- Fix: the CP1 gate answers `-32602` on a gated method whose params do not parse; the committed-head layer does
  the same on every method it resolves (`reads_latest`), with a head and in the start-up window. Methods neither
  layer reads are forwarded as before.

### N2: the committed-head layer read tags case-sensitively
`block_ref` compared `text == "latest"` and parsed numbers with `from_str_radix`; `Tags::capped` and the
`pending` check were exact matches too. `Latest`, `LATEST`, `Safe`, `0XB` reached reth as its own tags: at the
pivot the placeholder block, past it possibly the uncommitted head N + 1.

- Fix: `block_ref`, `Tags::capped`, the `pending` check and `names_a_held_tag` read with
  `alloy_eips::BlockNumberOrTag` (case-insensitive tags, `0X`, zero-padded quantities).
- `trace_filter` reads its range with ruint, which `BlockNumberOrTag` does not cover (`0o13`, `11_`, a JSON
  number). The layer parses the filter as `TraceFilter`, rewrites both ends as canonical quantities, then clamps;
  a filter that type rejects is `-32602`.
- A 66-character zero-padded quantity is read as a number here as in the CP1 gate; for a `BlockId` method it is a
  hash no block has, so answering it as a number above the head changes nothing real (review N4, no action).

### N3, N5, N6
- N3: `named_and_unreadable_parameters_are_refused_by_this_layer_alone` runs the committed layer without the CP1
  gate under it, on a genesis-synced validator and in the start-up window. In the window a named request is now
  answered `-32602` before the retryable `-32002`.
- N5: `N42_STARHUB_PORT` is read before the node is launched (next to the epoch-schedule check), so a bad value
  stops a Profile-1 node with nothing bound. It is read with `var_os`; a value that is not Unicode fails too.
- N6: a filter with `fromBlock: "latest"` (any case) installed at the pivot starts like one with no `fromBlock`:
  empty at H, then H + 1.

### Tests added
- `parameters_that_do_not_parse_as_a_whole_are_refused` (`cp1_rpc/tests.rs`, raw text); the layer test sends one
  row alone and as a batch.
- Every N1 row, alone and as a batch entry, through the node's middleware order on a CP1 node with a committed
  head and on a CP1 observer (`assert_unreadable_requests_are_refused`).
- `tags_and_numbers_are_read_in_every_spelling_the_server_accepts`: the N2 rows at the resolver and through the
  stack past the pivot; the pivot rows are in `a_cp1_start_answers_latest_at_the_pivot_without_its_body`.
- `an_unreadable_port_stops_a_profile1_node` gained the non-Unicode row.

### What is true after these fixes
- A request to a gated method is checked by the CP1 gate or answered `-32602`; the paths found by two reviews
  are closed and tested. This is a claim about the listed methods over HTTP and WS, not a proof that no other
  encoding exists. The "Not gated" list above still applies.

## 5. Third review (37ff5f1e): a null or ignored `blockHash`

Review: `/data/n42-build/audit-notes/n42-26-pr155-review-37ff5f1e.md`. N1 and N2 confirmed closed, verdict merge;
one more read difference in the committed-head layer, older than this PR, fixed here.

### R1
The layer took the presence of the key `blockHash` as "this filter names one block" and left the filter alone
(`clamp_range_at`, the filter install, the poll). The server does not: alloy reads `"blockHash": null` as no
hash, and reth 2.11's `trace_filter` ignores the hash whatever its value. So `eth_getLogs [{"blockHash":null}]`
on a validator returned the logs of the uncommitted block N + 1, and at a CP1 pivot `[]` instead of `-32010`.

- Fix: `names_a_block_hash()` counts the hash only when it is not null, in the three places. `clamp_range_at`
  removes a null `blockHash` and clamps the range as for `[{}]`.
- `trace_filter`: `canonical_trace_range` drops `blockHash` (reth ignores it), so the range is always ended at
  the committed head. At a pivot with a committed head a hash-only `trace_filter` is now `10..10` and refused
  with `-32010`, which closes the pivot case listed under "Not gated" for such nodes. If a later reth honours
  `blockHash` in `trace_filter`, this drop has to go with it.
- A filter installed with a null hash is kept by the layer and polled from the committed head (at a pivot, from
  the first block with a body).

### R2, R3
- R2: the "does not parse" answer in `resolve_at` is not reached from `action()`, which checks first; it is what
  `resolve()` answers on its own and now has a direct test.
- R3, not changed: in the start-up window a `trace_filter` with an explicit range in a non-canonical spelling
  (`"0XB"`, `11`) is rewritten, so it gets the retryable `-32002`, while the same range spelled `0xb` passes. The
  client retries and succeeds.

### Tests added
- `a_null_or_ignored_block_hash_does_not_hide_a_range`: every R1 row at the resolver and on a validator through
  the stack (block 11 is never read), the installed filter, `trace_filter [{"blockHash":..,"toBlock":"0xb"}]`.
- The pivot rows in `a_cp1_start_answers_latest_at_the_pivot_without_its_body`.

## Node check
A debug build of this branch, started twice as a Profile-1 follower (`N42_FOLLOWER_MODE=1`, no validator key) on
a 7-validator test genesis (chain 4361), all ports on 127.0.0.1, 25 s each, listening sockets read with `ss`:

| `N42_STARHUB_PORT` | Sockets of the node | `certs/` in the consensus dir | Log |
|---|---|---|---|
| 39941 | tcp 39201 (http), 39401 (authrpc), 39761 (consensus), 39861 (EL); udp 39761, **udp 39941** | written | `mobile star hub started addr=127.0.0.1:39941` |
| 0 | the same four tcp sockets; udp 39761 only | not created | `mobile StarHub disabled (N42_STARHUB_PORT=0): no listener bound` |

Both runs answered `eth_chainId`, logged no ERROR and no panic, and stopped on SIGTERM. The check did not include
a validator signing blocks with the hub off; the packet loop's path there is the existing "no sessions" skip.

## Status
- [x] Hub off switch, tests.
- [x] `eth_newFilter` and `trace_filter` gated, tests.
- [x] Review fixes M1, M2, M3, L1; module doc, tests and this log for L3, L4, L5.
- [x] Second review: N1, N2, N3, N5, N6.
- [x] Third review: R1, R2; R3 noted.
- [ ] `trace_filter` with only `blockHash` while `latest` = H on an observer; IPC.
- [ ] `eth_feeHistory` below the first real header.
- [ ] Cutover manual: replace "firewall P_HUB" by `P_HUB=0` once a pin contains this change (the launcher is
      frozen for pin 104df49c and its port check would need a look at port 0).
