# devlog-284: Profile-1 connection allowlist (flood ruling phase 1, 2026-12-16)

Ruling: `/data/n42-build/audit-notes/RULING-flood-phase1-connection-allowlist-2026-12-16.md`.
Branch `feat/p1-connection-allowlist`, from main.

## Design decisions
- **Where it is enforced: the connection.** rust-libp2p's
  `allow_block_list::Behaviour<AllowedPeers>` (always built into libp2p 0.57;
  no feature flag) is the first field of `N42Behaviour`, wrapped in a
  `Toggle`.
  - Declared first, so a refused connection is denied in
    `handle_established_inbound_connection` /
    `handle_pending_outbound_connection` before request-response or any other
    child records it (the stale-`ConnectionId` hazard the
    `connection_limits` comment describes).
  - A refused peer gets no stream: no gossip, no IDONTWANT, no
    duplicate-cache entry, no request-response, no direct stream.
- **Not a pubsub blacklist.** gossipsub 0.50 sends IDONTWANT (messages over
  1024 B, `behaviour.rs:1952-1974`) before its blacklist check
  (`message_is_valid`, `:1848` called at `:1978`) and inserts the
  duplicate-cache entry at arrival (`:1984`). A blacklist would therefore
  still let a refused peer suppress honest copies. See docs/01 item 17.
- **Config, by peer id only (no wire change):**
  - `N42_PEER_ALLOWLIST_MEMBERS`: the validator members. These are watched:
    a member unconnected for more than 60 s is an ERROR, repeated every
    minute.
  - `N42_PEER_ALLOWLIST_EXTRA`: the operator's relays, followers and
    observers. Allowed, not watched.
  - Both names are added to the Profile-1 environment allowlist (V14-4).
  - An entry that is not a peer id stops the start (a node must not run on a
    list it did not read in full). The node's own id in a shared list is
    skipped.
- **Empty list on a Profile-1 validator:** the node starts with no allowlist
  (frozen launchers pass none), logs an ERROR every minute and sets
  `n42_peer_allowlist_peers` to 0 (ruling point 3).
- **Where it applies:** Profile-1 validators only (`profile1 &&
  !follower_mode`). Relays, followers and other profiles log a WARN and
  ignore the lists.
- **Trusted peers outside the list:** `N42_TRUSTED_PEERS` entries the list
  refuses are an ERROR at start. They are not silently added.
- **StarHub and the phones' feed:** StarHub is its own quinn QUIC endpoint,
  not this libp2p swarm, so the allowlist does not touch it. On a relay
  nothing changes: phones attach to relays as before, and a relay's chain
  feed comes from its validator connection (it must be in `..._EXTRA` on the
  validators it dials).

## Implementation
- `crates/n42-network/src/peer_allowlist.rs`:
  - `PeerAllowlist { members, extra }` with `parse`, `from_env`,
    `allowed(local)`;
  - `AllowlistWatch` (a pure tick: `Alarm::NoList` once a minute, and
    `Alarm::MemberUnconnected` after 60 s, then once a minute);
  - unit tests.
- `transport.rs`: `TransportConfig::peer_allowlist: Option<HashSet<PeerId>>`.
- `service.rs`:
  - `set_peer_allowlist_watch`, checked on the 5 s reconnect tick;
  - gauges `n42_peer_allowlist_peers` and
    `n42_peer_allowlist_members_unconnected`;
  - `n42_peer_allowlist_refused_total{direction}`, counted from
    `ListenError::Denied` / `DialError::Denied` whose cause is `NotAllowed`.
- `main.rs`: wiring for Profile-1 validators; `trusted_peer_ids()`.

## Tests (ruling point 8)
1. **Unit test** `profile1_allowlist_refuses_an_outsider_before_any_stream`.
   - An outsider dials a Profile-1 validator service and publishes a valid
     H2 Decide every 100 ms for 4 s.
   - The validator's gossip receives 0 messages, and the outsider holds no
     connection.
   - A member then sends the same bytes: delivered and accepted (so the
     outsider left no duplicate-cache entry).
   - Negative control: the same test with no list fails (1 message received
     from the outsider).
2. **Cell** (`/data/n42-build/perf/n42-26/p1restart/allow-cell.sh`; 7
   members, test genesis and fresh test keys; relay r0 and follower f0 are
   Profile-1 followers; f0 dials r0 and m0).
   - (1) All seven with lists (`EXTRA` = r0): every member commits, and r0
     and f0 follow at the same head. Each member has 0 ERROR, 7 allowed and
     0 members unconnected. m0 refused 8 inbound connections (f0's dial), and
     f0 follows through the relay.
   - (2) 5000 msg/s of forged-certificate H2 Decides at r0 for 60 s (300,050
     sent): view elapsed on m1 before the flood was median 999 / p95 1008 /
     max 1013 ms (61 views), during it median 999 / p95 1008 / max 1010
     (63 views); heads equal. **Caveat:** r0 runs only the structural AM36
     check, so the forged messages went on to the validators. m1 rejected
     about 72k of them at the H2-v4 signature check ("aggregate signature is
     malformed") in one minute, and they were forwarded between members.
     Commit times did not move at this rate, but relay verify-before-forward
     (ruling point 4) is what keeps them off the validators.
   - (3) m6 restarted with one member id replaced by an unknown id: ERROR
     `configured member unconnected for over a minute` naming the stale id
     after 60 s. m6 refused the real member (10 inbound refusals), and the
     cell kept committing (100 views, median 999 ms).
3. **First cell attempts.**
   - The new names were refused by the V14-4 environment allowlist; fixed by
     registering them.
   - The flood tool's forged bitmap was malformed; fixed.

## Status
- [x] connection-level allowlist, config, ERRORs and gauges
- [x] point-8 tests: outsider refusal, 7 with lists, stale id, follower behind
  a relay, a 5000 msg/s flood at the relay
- [ ] relay verify-before-forward (the queue code on `fix/consensus-member-gate`,
  ruling point 4): separate change
- [ ] second review before merge (ruling point 9)

## Next
- Second review; CI on the branch head.
- Point 7: R7 stays until every validator runs a version with the list and its
  list is recorded.

## Second round (2026-12-16, coordinator and gov5 checks)
- **Stale-member ERROR.** It names the validator index and the peer id. The
  members list takes `<index>=<peer id>` entries; a bare id logs index `-`.
- **Refused connections.** They are tallied per (direction, peer) and
  reported in at most one WARN line per minute, never one line per
  connection.
- **Stable identity.** A list without `N42_P2P_KEY` stops the start: an
  unbound Profile-1 validator would otherwise take a random peer id at every
  start, and every list would refuse it. The key is a file outside the
  datadir, so a wiped or rebuilt datadir keeps the peer id.
- **Validator gossip path.** Unchanged; the branch touches only the
  connection layer.
- **Flood sweep.** Forged H2 at the relay, 2.5k-40k/s offered
  (`/data/n42-build/perf/n42-26/ALLOWLIST-FLOOD-SWEEP-20261216.md`):
  - the relay passes at most about 3.6-3.9k/s;
  - each validator spends about 0.55 core per 1k/s forwarded;
  - the lane never overflowed;
  - the first slow view came at about 3k/s, single view timeouts at
    3.6-3.9k/s, and nothing moved at 1.6k/s.
  Recorded in docs/01 item 17.
- **Rejection WARN.** The validators' per-message rejection WARN ("rejected
  canonical Gov5 participant message", "rejected H2-v4 participant
  message") is now at most one line per 10 s per kind, carrying the count
  suppressed since the last line.

## Second review (2026-12-16, f680e26e: OK with notes)
Review note: `/data/n42-build/audit-notes/n42-26-p1-connection-allowlist-review-opus-2026-12-16.md`.

1. **StarHub behind the list.**
   - The mobile StarHub is a second, unfiltered endpoint: its own quinn
     endpoint, on by default, port 9443, up to 10k connections per shard.
   - With the list on, it starts only when `N42_STARHUB_PORT` is set
     explicitly (`starhub_off_behind_allowlist`). When set, an ERROR "public
     endpoint on a validator" is logged at start.
   - Runbook (for the version that carries this; nothing changes for the
     pin): the cutover's StarHub `$P_HUB` under R7 must not be exported on
     validators with a list, since phones belong on relays. A validator that
     must keep its hub exports it and accepts the ERROR line.
2. **Loud at start.** `PeerAllowlist::start_findings` compares the list with
   the validator set and the dial addresses. Each finding is one ERROR with
   the validator index:
   - a validator index without an entry;
   - an entry whose id differs from the configured `p2p_peer_id`;
   - a member with no dial address in `N42_TRUSTED_PEERS`.
3. **Refusal map capped.** At most `REFUSED_TRACKED_MAX` (256)
   (direction, peer) pairs are tracked per WARN interval; the rest is one
   `others` count. A fresh key per handshake costs no more memory, and the
   sort stays bounded.
4. **Tests in the repo** (`n42-network` service tests, real QUIC swarms,
   real wire-encoded H2 messages through the real gossip and direct-stream
   paths; BLS is checked by the orchestrator, not here):
   - `a_seven_member_fleet_with_lists_delivers_every_message`: 7 members
     with lists; each connects to the 6 others and gets every other
     member's Decide.
   - `a_stale_member_id_isolates_that_member_and_the_watch_names_its_index`:
     members 0-5 hold a stale id for validator 6. The six deliver among
     themselves; validator 6 gets nothing and holds no connection. The watch
     of each of the six names index 6 and only it.
   - `profile1_allowlist_refuses_an_outsider_before_any_stream` now also has
     the outsider copy an honest vote first. A member relays it later and it
     is delivered, as is the member's copy of the Decide.
   - Gating: `allowlist_gate` (On / Ignored / Off; a list without
     `N42_P2P_KEY` refuses the start). The validator role is
     `consensus_msg_member`, so observers no longer run the list. Source
     checks pin the wiring.
   - `allowlist_flood_at_a_relay` is marked as a tool, not a test.
   - The full fleet with real consensus (commits) remains the cell
     (`allow-cell.sh`).
5. **Discovery off.** With the list on, mDNS and the DHT are switched off
   (WARN if they were requested).
6. **Recorded in docs/01 item 17, no code:**
   - pending inbound connections are unbounded (no safe number for
     `with_max_pending_incoming` yet; phase 2);
   - `N42_P2P_KEY` is checked only as "set" (the inline-hex WARN stays; the
     runbook says @file).

Checks:
- n42-network lib: 367 passed, 2 ignored (the flood tool and a bench);
- n42-node gate tests pass;
- clippy (n42-network, n42-node-bin, all targets): clean.
