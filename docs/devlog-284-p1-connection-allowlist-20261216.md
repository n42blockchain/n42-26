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
