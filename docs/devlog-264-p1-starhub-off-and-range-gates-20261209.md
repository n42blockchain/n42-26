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
  the first block with a body. A filter that could only return part of its range is refused when it is installed.
- `trace_filter` is gated by `fromBlock` and `toBlock` (new `Kind::Traces`; lowest block = the first block with a
  body). The ends are plain quantities, accepted as hex or decimal strings or JSON numbers. Block 0 is refused:
  genesis is stored, but there is no gap-free range from it. An omitted end is `latest` and passes.
- Both answer `-32010 "block below the snapshot"` with the usual `data`.

### With a committed head
The committed-head layer keeps log filters itself and sits outside the CP1 layer, so `eth_newFilter` does not
reach the gate there. The filter is installed, and `eth_getFilterLogs` / `eth_getFilterChanges` answer `-32010`
when the stored range starts below the snapshot, because the layer reads the filter through `eth_getLogs`, which
is gated. The answer is an error, never a partial list. Refusing at install there would need the committed layer
to know the snapshot bounds; not done.

### Not gated (listed, not hacked)
- `eth_feeHistory`: its range is `newestBlock - blockCount + 1 ..= newestBlock` and can reach below the first real
  header, where it would read placeholder headers. Gating it needs the resolved `newestBlock` and the count; left
  for a follow-up.
- `eth_subscribe` `logs`: fed from the committed head, new blocks only.
- Filters read by id (`eth_getFilterLogs`, `eth_getFilterChanges`): no range in the request; covered at install
  or through `eth_getLogs` as described above.
- Native-snapshot (non-CP1) nodes have no such gate at all (devlog 262).

### Tests
- `a_log_filter_is_refused_when_it_is_installed`, `a_trace_filter_range_below_the_first_body_is_refused`
  (`cp1_rpc/tests.rs`).
- `a_cp1_start_answers_latest_at_the_pivot_without_its_body` (the node's middleware order) now also reads a
  filter installed below the snapshot and calls `trace_filter` there.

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
- [ ] `eth_feeHistory` below the first real header.
- [ ] Cutover manual: replace "firewall P_HUB" by `P_HUB=0` once a pin contains this change (the launcher is
      frozen for pin 104df49c and its port check would need a look at port 0).
