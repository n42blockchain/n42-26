# Runbook draft: n42-26 version after the pin (committed-head rule + connection allowlist)

Not for the pin. Draft for the version that carries the committed-head rule (devlog-283) and the connection allowlist (devlog-284).

## R10 — divergence flag (coordinator ruling 2026-12-16, verbatim)
`committed_head.DIVERGED.json` beside `committed_head.bin` means this validator saw a VERIFIED commit that conflicts with its committed head and has stopped voting and proposing. It is treated as a divergence report:
1. Do not delete the flag, do not restart-loop, do not rebuild yet; copy the flag, the marker, the vote journal and the node log off the datadir first.
2. Report at once to the chain's operations owner — removing the flag is the owner's decision, never the operator's alone and never an automated step.
3. Compare the flag's two blocks and its CommitQC with the committed chain of at least 2f+1 other validators (5 of 7), by hash at both heights.
4. If this node's own data is wrong: the node starts in a new data directory under R5 (floor = the higher of: highest network view + 60; one above every view this key may have signed in, Timeouts included; one at a time), and the flag goes with the old datadir; it is not removed in place.
5. If two conflicting commits both verify: this is a safety failure — no validator is restarted, rebuilt or upgraded, all evidence is kept, and the owner decides.

A single node's flag does not by itself halt the others; the instruction is to freeze changes.

Pending commit (n42-52 ruling 2026-12-17): the ERROR "a verified commit is pending ..." (the node waits to vote until it can place the commit against its committed head) lasting minutes is reported to the operations owner like a divergence report: steps 1-3 apply, nothing is deleted or restarted, and the owner decides. The ERROR "pending commits at their bound" means this node signs nothing until it is restarted; report it the same way before any restart.

Health of a 26 member on a mixed fleet (n42-52 ruling 2026-12-17, rehearsal B):
- A 26 member votes only after it has executed the block (import-gated vote; a permitted stricter local policy). The other clients vote before executing.
- So the max view in a 26 member's vote journal may lag the committed view. In rehearsal B, m6 voted in 275 of 784 follower views and m5 in 57 of 212. This is normal.
- The health signal is EL head = fleet head plus "Finalized" lines, never the member's own votes.

## Connection allowlist (Profile-1 validators; devlog-284)
- `N42_PEER_ALLOWLIST_MEMBERS` = every validator as `<index>=<peer id>`, including this node; `N42_PEER_ALLOWLIST_EXTRA` = the operator's relays, followers and observers.
- A list requires `N42_P2P_KEY`. Give the key as `@file` (mode 0600, outside the datadir), never inline hex: an inline key gets a WARN at start.
- Before the start, every start-time ERROR under `n42::net::allowlist` must be cleared: a validator index without an entry, an entry that differs from the configured peer id, or a member with no dial address in `N42_TRUSTED_PEERS`.
- After the start, the ERROR "configured member unconnected for over a minute" names a validator index: check that member's peer id in every list.
- StarHub (R7): run a validator with `P_HUB=0` (the launcher passes it as `N42_STARHUB_PORT=0`), because phones belong on relays. No hub is created and no UDP port is bound; the node logs "mobile StarHub disabled (N42_STARHUB_PORT=0): no listener bound".
  - Do not leave `P_HUB` unset: the launcher refuses to start without it. Any other port starts the hub, and with a list on the node logs the ERROR "public endpoint on a validator".
  - This holds for main 1b3e2b57 or later, not for the pin 675a9448: the pin always starts the hub and gives 0 no special meaning. On the pin, `P_HUB` is a fixed free port below 32768 and the host firewall drops inbound UDP to it.
- mDNS and the DHT are switched off while the list is on.

## StarHub and validator duties (accepted by the coordinator 2026-12-16)
- No validator duty needs the hub: consensus and block production take no hub or phone-attestation input.
- Profile-1 rewards come from the genesis withdrawal source, not from phone attestations.
- With the hub off, a validator loses only its own attestation metrics, RPC fields and mobile evidence; those live on the relay.
- Relay shape: phones connect only to the relay's StarHub, and the relay builds packets from its own executed chain.

## Recorded with the allowlist approval (2026-12-16)
- Default off: every existing launcher passes an empty list.
- The allowlist is on main but in no pin set.
- Turning it on for n7 is an upgrade-runbook change; R7 stays until every validator runs it.
- The committed-head rule is Profile 1 only, and in no pin set until the real-data baseline.
