# devlog-245: `/rpc/view_cert/1` (TC gap) and ruling A (2026-12-05)

Branch `feat/view-cert`, two commits:

1. `network, consensus-service: /rpc/view_cert/1 closes the TC gap`: the
   cross-client TC-gap rule, draft 3 (`tc-gap-rule-draft.md`, sha256
   b7efd0e3...9989).
2. `consensus, network: refuse a non-zero changes_hash on every H2-v4
   Commit-domain path`: cross-client ruling A, the regenerated V14-1 and
   view_cert vectors, and gov5's finality fixture now refused.
3. `view_cert: space asks per member by 1.05 s and defer, never skip` and
   `view_cert: drop a reply whose epoch set is unknown (rule draft 4)`:
   the two draft-4 amendments. The rule text is now draft 4
   (`tc-gap-rule-draft.md`, sha256
   3faeff2b121f29a7679655d25ae6639d0e766dcd0bf6f4179dec497ebc8340b3).

## 1. The rule

A node that missed a TC sits in its view until a later certificate reaches
it by gossip. Draft 3 adds a pull for the missing certificate:

- **R1, wire.** The protocol is `/rpc/view_cert/1/ssz_snappy`.
  - Request: `view u64 LE`, 8 bytes.
  - Response: `0x00 ‖ cert_kind ‖ changes_hash(32) ‖ cert_len u32 LE ‖ cert`.
    The body cap is 37 + 1292 = 1329 (the TC at 4,096 validators).
  - Or `0x03 0x00`, RESOURCE_UNAVAILABLE. The reader decides on the code
    byte alone.
  - Kinds 1-3 reuse the view-report encodings. Kind 4 (JC) is refused as
    `unknown_kind`.
- **R2, server.** The server answers with the highest `enter()` certificate
  it holds as verified, the QC winning a tie, only when that enters above
  the asked view. It answers members only, at most once per member per
  second. The body is unsigned, so the server answers even while E < S
  keeps view reports silent.
- **R3, client.**
  - (a) In the AM42 start view after the AM42 Timeout, each member is asked
    once as its connection comes up.
  - (b) After each own Timeout(v), each connected member is asked at 1, 3
    and 7 s, then every 8 s, before the armed timeout.
  - Any view change cancels every pending ask.
  - At most one request per member per scheduled ask, and per second.
- **R4, receipt.**
  - A reply entering at or below the view is ignored without penalty.
  - Otherwise the certificate is verified exactly as by gossip.
  - A certificate that fails is one misbehaviour of its sender.
- **R5.** Additive: v1.4 is unchanged.

## 2. Design decisions

### The same path as gossip (condition 1)

A gossiped QC arrives as an unsigned PrepareQC (Vote domain) or Decide
(Commit domain). A view_cert QC is wrapped in exactly that message and
handed to the orchestrator's message path. The old ConsensusMessage arm is
now `process_consensus_message` / `finish_consensus_input`
(`orchestrator/mod.rs`), shared by both callers.

A gossiped TC only arrives inside a NewView, which also carries the
leader's signature. That signature is not part of the certificate, so the
NewView TC handling was split:

- `process_new_view` checks the leader signature, then calls
  `enter_view_by_received_tc`.
- `process_view_cert_tc` (`n42-consensus/src/protocol/timeout.rs`) does the
  AM34 check, computes the target `view_after_tc(tc.view)`, and calls the
  same function: the stale-adopt branch below the view, the TC
  verification, the embedded-QC verification, the lock update and the view
  advance.

The orchestrator test `r4_tc_reply_is_processed_exactly_as_the_gossiped_new_view`
runs twin engines and compares the view, the lock, the TC record and every
engine output.

Alternatives considered:

- A dedicated verifier in the orchestrator. Refused: the condition forbids
  a copy.
- Fabricating a NewView with a dummy signature. Refused: it would fail the
  leader check, or would need a bypass flag inside the engine.

### The server returns only what it holds as verified (condition 2)

The view-report candidate builder was extracted as
`held_certificate_candidates` (`orchestrator/view_report.rs`). It returns:

- the lock;
- the last CommitQC;
- the highest TC formed or verified;
- the best entry certificate.

Each QC passes the same domain filter the view report uses, and is served
with the zero changes_hash. On H2-v4 that is the only hash a Commit QC is
signed over. `pick_view_cert` drops JCs and anything over the TC cap.

### Rate bounds on both sides (condition 3)

- **Server.** The network layer drops requests from non-members before the
  orchestrator sees them. Members go through a `ServeQueue` with a
  `ServeLimiter` of 1 s, shared code with view_report.
- **Client.** `AskLimiter` holds 1 s per member, whatever the trigger
  ((a), (b), reconnects).
- Tests: the libp2p test `view_cert_serves_members_only_once_per_second`
  (`service.rs`), the client unit tests in `view_cert.rs`, and the
  orchestrator R3 tests.

### Codec (condition 4)

`crates/n42-network/tests/view_cert_vectors.rs` reads n42-rs's
`view_cert_vectors.json` byte for byte and pins its sha256. Every case
runs; none is skipped. The response `body` is the byte-exact contract. Our
reader decodes rs's `wire` (snappy) to the same body, and our own wire as
well.

### Ruling A: one rule for a carried changes_hash

On H2-v4 (Profile 1) the Commit domain is signed over the zero
changes_hash. `ConsensusSigningProfile::commit_message` pins zero, and gov5
and n42-rs do the same. Before this change the n42-26 paths disagreed:

- The engine and the gossip path verified over zero and ignored the carried
  hash, so a QC carried with any hash was accepted.
- The view report verified over the carried hash, through
  `verify_h2_v4_commit_qc_with_changes`.
- The gov5 finality verifier also verified over the carried hash, and
  accepted the 0x33..33 fixture.

Ruling A unifies them. One rule, `quorum::commit_changes_hash_admissible`,
refuses a non-zero carried hash on H2-v4 before any pairing. It runs:

- first in `verify_commit_qc_with_profile`;
- in the commit fallback of `verify_qc_any_domain_with_profile`;
- in view_report check 4, for kinds 2 and 3, before decode, as
  `changes_hash`;
- in view_cert, for kinds 2 and 3 (`require_v4_zero_changes_hash`), as
  `changes_hash`;
- in the gov5 finality and shadow verifiers (`h2_finality.rs`);
- in the late CommitVote evidence.

`verify_h2_v4_commit_qc_with_changes` lost its last callers and was
deleted. The Native profile still signs and verifies over the carried hash.

## 3. Problems

- **`cargo fmt --all` reformats the whole repo**, which is not fmt-clean.
  Each touched file was formatted alone. Files whose HEAD is not
  fmt-clean (`quorum.rs`, `h2_finality.rs`, `service.rs`, ...) got a
  three-way merge (`git merge-file`), so only the edited regions are
  formatted.
- **The schema-1 V14 fixture.** `fixtures/v14-draft` was deleted.
  - `v14_draft_vectors.rs` now reads the `v14-jc` copy (schema 5). That
    file carries everything the test needs: keys, set id, items 2 and 3,
    and the non-JC item-1 entries.
  - Schema 1's TC-sized caps and its kind-4 `refuse_unknown_kind` were
    already superseded by the JC amendment. Its stale accept entry is gone
    under ruling A.
  - `v14_jc_untouched_entries_equal_schema_1` compared the two files and
    was removed with schema 1.
- **The vectors were regenerated twice** while the work was in progress.
  The final pins are the ones in section 5.

## 4. Status

- [x] R1 codec, R2 server, R3 triggers and limiters, R4 receipt.
- [x] Conditions 1-4 tested.
- [x] Ruling A on every H2-v4 Commit-domain path. The gov5 fixture is now
  refused, with its bytes and sha pin unchanged.
- [x] Clippy `-D warnings` on n42-network, n42-consensus,
  n42-consensus-service and n42-node-bin. Tests of the three crates pass.

## 5. Pins

- `view_cert_vectors.json`: b66f3ee9...a24e (rs feat/view-cert c8e518694).
- `v14_draft_vectors.json` (`fixtures/v14-jc`): 2619aac9...beaf.
- V14 spec draft: 5f34f247...6058.
- `h2_v4_finality_v1.json`: feacd6d0...3488 (unchanged).

## 6. Next

- Run a devnet with a node isolated across a TC. Check that it leaves the
  view on the first (a) or (b) reply.
- Known edge case: a request sent exactly 1 s after the last one may reach
  the server less than 1 s later and get no reply. The next scheduled ask
  covers it.

## 7. Follow-up: ask spacing per member (rs review point 1)

**Problem.** The server answers a member at most once per second. Its
`ServeLimiter` measures the window from the instant the swarm hands up the
decoded request (receipt): a request is dropped when `now - last_answered
< 1 s`, and a dropped request does not move the window.

The client limiter used the same 1 s window and *skipped* a request that
came too soon. Suppose an (a) ask (connection up) and a (b) step (1 s after
the own Timeout) fall less than 1 s apart:

- the client skipped the (b) ask;
- at exactly 1 s, transport jitter could also bring it under the server's
  window, so the server dropped it.

Either way the member waited for the next step, at 3 s.

**Fix.** `AskLimiter` now spaces consecutive requests to a member at least
`VIEW_CERT_CLIENT_INTERVAL` = 1.05 s apart, across every trigger. A
request due sooner is deferred to the earliest allowed instant:

- `request` records the request, or marks it deferred (one pending request
  per member);
- `next_deferred` feeds the view-cert timer (`view_cert_deadline`);
- `take_deferred` sends the requests whose time has come;
- `cancel_deferred` runs on a view change, together with the asker's
  cancellation, so a view advance still cancels everything.

**Tests.**

- `r3_a_ask_then_b_ask_due_at_0_6_s_is_delayed_to_1_05_s`: an (a) ask at
  t = 0 and a (b) step due at 0.6 s; the (b) ask is sent once, at 1.05 s.
- `client_limiter_bounds_a_view_to_one_request_per_member_per_step`: over
  60 s the requests go out at 0, 1.05, 3, 7, 15, ..., 55 s, all at least
  1.05 s apart.
- The orchestrator test `r3b_...`: a deferred step fires at 1.05 s after
  the first requests and sends each member once. A view change clears the
  deferred requests.

## 8. R4 and a certificate from an epoch with an unknown set (rs review point 2)

No change, report only. view_cert runs only on H2-v4 (Profile 1). There
`EpochManager::set_fixed_membership(true)` (`bin/n42-node/src/main.rs`)
makes every epoch resolve to the genesis set, so no epoch has an unknown
set. Without fixed membership, a reply follows exactly the gossip path:

- **Kind 1** (PrepareQC) within `FUTURE_VIEW_WINDOW` (50 views):
  `try_qc_view_jump` fails with no penalty while the set is unknown
  (`state_machine.rs`, the `resolve_qc_validator_set(qc).is_ok()` guard),
  and the message is buffered in `future_msg_buffer`. Beyond the window it
  is dropped.
- **Kind 2** (Decide) is exempt from buffering. `process_decide`
  →`resolve_qc_validator_set` returns `InvalidQC("validator set
  unavailable")`, so the certificate is dropped.
- **Kind 3** (TC) is verified against `validator_set_for_view(tc.view)`,
  which falls back to a known set. If that does not verify it, the TC is
  dropped.
- **Penalty.** For kinds 2 and 3, view_cert counts these errors as a
  misbehaviour (`is_certificate_fault`). That is a false penalty if the set
  is merely unknown. It is unreachable on Profile 1 and left unchanged
  pending rs's amendment.

## 9. Rule draft 4: R4 drops a reply that cannot be verified yet

Draft 4 (sha256
3faeff2b121f29a7679655d25ae6639d0e766dcd0bf6f4179dec497ebc8340b3) makes
two changes:

- It confirms R3's 1.05 s per-member spacing (section 7).
- It changes R4. A reply that cannot be verified yet, for example because
  the set of its epoch is unknown, is dropped. It is not buffered, it is
  never a penalty, and the next ask retries.

`handle_view_cert_response` now checks, before handing the certificate to
the engine, that the set is known
(`EpochManager::known_validator_set_for_view`) for:

- a QC's view;
- a TC's view and its non-genesis HighQC's view.

If any set is unknown, the reply is dropped with no penalty. The (b)
schedule is untouched, so the next ask goes out.

**What section 8 reported before this change.**

- Kind 1 (PrepareQC) was neither buffered nor refused. The engine's QC
  view jump verifies against `validator_set_for_view`, which falls back to
  a known set. A QC signed by that set therefore jumped the view, without
  the set of the QC's own epoch.
- Kind 2 was refused as `InvalidQC` and wrongly penalized.
- Kind 3 was verified against the fallback set, like kind 1.

**Test.**
`r4_unknown_epoch_reply_is_dropped_without_penalty_and_asks_continue`
uses epochs of 20 views with no staged next set:

- kinds 1, 2 and 3 for epoch 1 are each dropped, with no penalty and no
  engine output;
- the asks stay armed, and the next scheduled ask goes to every member.

With the check disabled, the test fails: kind 1 jumps to view 26.

On Profile 1, `set_fixed_membership(true)` resolves every epoch to the
genesis set, so this path does not fire there.

## 10. Fix: the member set after a restart (mxv1 case B), rule draft 6

**What happened.** In the live mxv1 round, m3 restarted from its journal.
Its view_cert asks went to nobody: `asked=0` at start and again at 1, 3, 7
and 15 s.

**Why.** The client's target set was `NetworkHandle::all_validator_peers`.
`validator_peer_map` is filled only in two ways:

- from a configured PeerId binding (`route_expected_validator_peer`);
  mxv1's genesis has none;
- after a verified single-validator consensus message from that peer
  (`authenticate_validator_peer`).

After a restart the other members had moved on and sent nothing, so the
map stayed empty. The server's members-only gate (`is_known_validator_peer`)
had the same gap: it refused a freshly restarted requester as
`not_member`.

**Why not bind peers at connect time.** Binding a peer to a validator
index when it connects would need a proof of the index, and there is none
before a consensus message:

- Noise authenticates only the libp2p key.
- identify carries a *claimed* index, mapped only against configured
  bindings.
- No H2 status exchange is signed with the validator's BLS key.

**Superseded first fix: the static trusted list.** The first version of
this PR (commit eecdbc0) asked and served the operator's static trusted
peers (`N42_TRUSTED_PEERS` and the dialed validator addresses). rs's rule
amendment, draft 5, replaced that with the rule below, so the trusted
list, its handle method and its trait method were removed again (commit
add1873). Draft 6 then changed only the global limit (see below).

**The rule: draft 6 (rs).** File `tc-gap-rule-draft.md`, sha256
`e6e5cf88f181652ca4c3691475954b9b5ba8e1ab0a7153c5747448894cde205a`
(draft 5 was `a3b2ead6f9a09df524360b78ae6b808293b5a55c70eaf4d16c5b3ccc94d443ca`).

- R2 (server):
  - It answers any connected peer. It never refuses one only because it
    has seen no consensus message from it, or cannot map it to a member.
  - Per-peer limit: one reply per second, keyed by the libp2p peer id.
  - Global limit: G = 2 (n − 1) + 8 replies per second in total to peers
    not mapped to a member. n is the validator count of the set of the
    server's current view, so G is 14 at n = 4 and 20 at n = 7. Draft 6:
    G counts and applies only to unmapped peers; a mapped member is held
    to the per-peer limit alone. Under draft 5, G was shared, so about G
    stranger peer ids asking once a second could use it up and starve the
    members. Residual (in the rule): right after the server's own cold
    start, before a member is mapped, that member competes for G until
    its first signed message.
  - The per-peer map is bounded with at least G + n entries (draft 6:
    member replies are recorded too). Entries older than 1 s may be
    evicted, and a full map never refuses what the two limits would admit.
  - Every refusal is logged at debug or above.
- R3 (client): "ask" means every mapped connected member, plus at most n
  connected unmapped peers per ask step, rotating through them across
  steps. The schedule, the 1.05 s spacing and the cancel rules are
  unchanged.
- R4 (receipt): applies whatever the sender.
  - A reply from an unmapped peer is verified exactly as gossip.
  - An unverifiable or low reply is dropped without penalty.
  - An invalid reply counts against the transport peer.

**Implementation.**

- `n42_network::view_cert::view_cert_global_limit(n)` is the one place
  that fixes G.
- `ViewCertServeGate` replaces the members-only gate and the serve queue.
  - The service passes `mapped` = `is_known_validator_peer(peer)` at the
    moment of the request (a configured binding or an authenticated
    consensus message).
  - An unmapped peer is checked against the global window
    (`GlobalReplyLimiter`, a 1 s deque) before the per-peer limiter, and
    charged to it when admitted. It takes the bounded stranger path of
    `ServeLimiter`: 4,096 entries, stale ones evicted first, and the
    oldest evicted rather than refusing.
  - A mapped member skips the global check, is not charged to it, and
    takes the member path of the per-peer limiter (at most one entry per
    member).
  - The map bound: a const assertion requires `ServeLimiter::MAX_STRANGERS`
    (4,096) ≥ G + n at `VIEW_CERT_MAX_SIZED_COMMITTEE` = 1024 (3,078), and
    a test checks it for every n from 1 to 1024.
  - A refused request is charged to neither limit.
  - Refusals are counted in `n42_view_cert_requests_dropped_total{reason}`,
    with reason `not_serving`, `global_limit`, `rate_limited` or
    `queue_full`. They are logged at debug, at most once per second per
    reason, with the suppressed count.
- n reaches the network through `ConsensusNetwork::set_view_cert_committee_size`.
  The orchestrator sets it on every view change from
  `validator_set_for_view(current_view)`. It is an atomic on the handle.
- **Client.** `view_cert_peer_classes` splits the connected peers into two
  sorted lists, both excluding this node's own index:
  - the mapped members;
  - the peers not in `all_validator_peers`.

  The targets differ by trigger:
  - An R3(b) step takes every mapped member plus n unmapped peers, from a
    rotating cursor.
  - R3(a) asks each mapped member once. It also asks each unmapped peer
    once as its connection comes up, until n of them have been asked in
    the start view (`ViewCertAsker::start_ask_unmapped`).
- Receipt is unchanged: it already verified every reply through the gossip
  path, dropped an unknown-epoch reply, and penalised the transport peer
  that sent an invalid certificate.

**Tests.**

- `restart_with_an_empty_member_map_asks_the_silent_connected_peers`
  (orchestrator), with no member mapped and four silent connected peers:
  - R3(a) at the AM42 start asks them (asked > 0), and R3(b) asks them
    again.
  - An unmapped peer's TC(10) moves the node to view 16, the first view of
    its own tenure, with no penalty, and the asks are cancelled.
- `ask_steps_bound_unmapped_peers_to_n_and_rotate` (orchestrator), with
  seven unmapped peers and one mapped member:
  - (a) asks the member and four unmapped peers, and a later connection is
    not asked;
  - each of two (b) steps asks the member and four unmapped peers;
  - together the two steps reach all seven.
- `view_cert_serves_any_connected_peer_once_per_second` (libp2p): a mapped
  member is not answered twice within a second, and an unmapped,
  unauthenticated connected peer is answered.
- `r2_gate_serves_any_peer_once_per_second_under_the_global_limit`:
  - fourteen peers are admitted at n = 4 and the fifteenth is refused as
    `global_limit`;
  - the per-peer limit is unchanged;
  - a refusal charges nothing;
  - the window moves on.
- `r2_gate_map_bound_never_refuses_what_the_limits_admit`: 8,192 distinct
  peers under G are all admitted.
- `r2_draft6_members_are_never_starved_by_the_global_limit`:
  - 14 unmapped peers saturate G at n = 4 and the 15th is still refused;
  - a mapped member is then served anyway;
  - unmapped replies are charged to G and member replies are not;
  - the member's per-peer limit still holds.
- `r2_draft6_limiter_map_holds_g_plus_n`: the map bound for n up to 1024.
- `r2_global_limit_is_2_n_minus_1_plus_8_per_second` and
  `r3a_unmapped_peers_are_asked_at_most_n_per_start_view` (unit).
- With the fix removed, both reproduction tests fail:
  - with the unmapped peers dropped from the client targets, the
    orchestrator test fails with `asked > 0`;
  - with the members-only gate restored, the libp2p test fails with "an
    unmapped connected peer is served".

## 11. Fix: R3(a) on a cold start (mxv2)

**What happened.** In mxv2, m3 was cold-started from a CP1 bundle: no
journal, and a vote floor of 288 above its start view 281. It sent no
view_cert asks; its log has no `view cert asks sent` line at all. On a
journal restart (case B) the asks worked: `trigger=start asked=2`.

**Which cause.** The log of node q5 settles the question.

- The trigger did not fire too early. The network layer logged the peer
  connections at 07:47:53.969Z. The orchestrator jumped to view 281
  (`CP1 anchor Commit QC adopted ... to_view=281`) at 53.977012Z. It
  handled the `PeerConnected` events only after that, at 53.977824Z and
  later. So the "connection up" trigger ran in view 281.
- The client was enabled. The node is a Profile-1 validator with the
  H2-v4 identity, so `with_view_cert` ran and `view_cert_enabled` held. The
  same node answered view_cert requests from 07:47:55 on.
- (a) was never armed in view 281. Arming happened only in
  `view_cert_on_start_timeout`, which runs when the AM42 start entry
  returns `TimedOut`. On a start without a journal, the AM42 start entry
  is not pending (`start_entry_pending` is `proposal_floor() > 0`), and
  the log has no AM42 line. Below its vote floor the node would sign no
  Timeout anyway, so R3(b) never armed either. The "connection up" trigger
  found (a) unarmed and asked nobody.

**Fix.** `ConsensusService::enter_start_view` replaces the bare
`adopt_cp1_anchor_qc` call at the top of `run`. It sets the start view
(the CP1 anchor's jump, else the stored or genesis view) and then calls
`view_cert_on_start_view`. That function arms (a) in the start view and
asks every peer connected at that moment. Later peers are asked as their
connections come up, as before.

- A CP1 adoption retried from the loop (output channel full) calls the
  same function when it succeeds.
- The AM42 start Timeout path is unchanged. Arming twice in one view asks
  no peer twice, because (a) is once per peer per start view.
- Unchanged: one request per peer, the 1.05 s spacing, at most n unmapped
  peers under (a), and the cancel on any view change.

**Note for the rule (rs).** R3(a) says that (a) applies once AM42 has
announced its Timeout for `v`. A node starting below its vote floor
announces none. This fix therefore arms (a) when the start view is set,
on every start path. The asks carry no signature, so asking before the
Timeout changes nothing for safety.

**Test.** `cold_start_asks_the_peers_connected_before_the_start_view`:

- Setup: no journal, so there is no AM42 start entry, and three peers
  connect at view 1 before the start view is set. Nothing is asked at
  that point.
- Asks: `enter_start_view` adopts the CP1 anchor QC(40), moves to view 41,
  and asks all three peers (asked > 0). A reconnection is not asked
  again.
- Reply: a peer's TC(41) moves the node to VAT(41) = 48 with no penalty,
  and the asks are cancelled.
- Without the fix: with `view_cert_on_start_view` made a no-op, the test
  fails with `asked > 0`.
