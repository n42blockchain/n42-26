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

## 10. Fix: the member set after a restart (mxv1 case B)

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

**Approach chosen: the operator's static trusted list.** n42-b2 preferred
binding peers to a validator index at connect time, if that is cheap. It
is not:

- Noise authenticates only the libp2p key.
- identify carries a *claimed* index. The service maps it only when it
  equals a configured `expected_validator_peer_ids` binding, which mxv1
  does not have.
- No H2 status exchange is signed with the validator's BLS key.

The only proof of an index today is a BLS-signed consensus message, and
silent peers send none. Binding early would need a new signed handshake,
which is a protocol change.

The static trusted list is already the operator's declaration of the
members' addresses: `N42_TRUSTED_PEERS`, and the auto-dialed deterministic
validator addresses, both registered through `NetworkHandle::register_peer`
with `trusted`.

**Implementation.**

- The service records those registrations in `static_trusted_peers`. Only
  the operator's `RegisterPeer` command adds to it, never the service's
  own reconnection upgrades, and this node's own PeerId is never added.
  The set is shared with the handle (`NetworkHandle::static_trusted_peers`)
  and exposed through `ConsensusNetwork::static_trusted_peers`.
- **Client.** The ask targets are the connected peers that are known
  members or on the trusted list, minus this node. The 1.05 s spacing, the
  schedule and the cancel rules are unchanged.
- **Server.** `is_view_cert_member_peer` serves a known member, or a
  trusted-list peer only while it is connected. The 1/s per-peer limit and
  the size caps are unchanged. This reads R2's "members only" with a
  trusted static peer standing for the operator's declaration of a
  member's address.
- **Replies.** A reply from a trusted peer that is not a member (for
  example a keyless follower) is verified exactly as any other reply.
  There is no trust in its content and no change to penalties.

**Tests.**

- `restart_with_an_empty_member_map_asks_the_trusted_peers` (orchestrator):
  - the node is the leader of the tenure that TC(10) leads to;
  - the validator peer map is empty, the trusted peers and one stranger
    are connected;
  - R3(a) at the AM42 start asks the trusted peers (asked > 0) and not the
    stranger, and R3(b) asks them again;
  - a trusted peer's TC(10) moves the node to view 16, the first view of
    its own tenure, with no penalty, and the asks are cancelled.
- `view_cert_serves_a_static_trusted_peer_before_it_authenticates`
  (libp2p): with no bindings and no authentication, a trusted requester
  is answered and a stranger is not. The node's own PeerId is never in its
  trusted set.
- Both tests fail when the fix is removed: the first with `asked = 0`, the
  second with no exchange.
