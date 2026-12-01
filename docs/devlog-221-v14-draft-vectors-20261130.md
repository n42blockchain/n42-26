# devlog-221: v1.4 spec draft vectors and the Profile-2 refusal

Date: 2026-11-30. Branch `test/v14-draft-vectors`, on main 8bd829b.

## What and why

n42-rs drafted the v1.4 cross-client amendments in `docs/V14_SPEC_DRAFT.md` (rs branch `docs/v14-spec-draft`, d8592225d). The three items are:
- V14-1: a signed view report as a separate req/resp protocol;
- V14-2: ProposalV2, which signs the justify, on Profile 2 only;
- V14-3: a local cache of failed aggregate checks.

The coordinator (n42-58) asked each client to:
- (a) decode the draft's vectors with its own codec;
- (b) prove that the testnet build (1e35881) refuses a Profile-2 genesis;
- (c) report anything it cannot implement.

Only tests change here. The node does not implement any v1.4 item.

## Tests

`crates/n42-network/tests/v14_draft_vectors.rs`, over a byte-exact copy of rs's `v14_draft_vectors.json` (sha256 pinned):
- `keys_and_set_id`:
  - pk_0..3 come from `BlsSecretKey::key_gen(keccak256("n42-v14-vector-key" ‖ i))`;
  - set_id is the keccak of the concatenated keys;
  - the genesis hash is `keccak256("n42-v14-vector-genesis")`.
- `v14_1_view_report`:
  - the cert decodes with `decode_h2_qc` and re-encodes byte for byte;
  - its Round-1 aggregate verifies with the node's H2-v4 domain and POP DST;
  - the 129-byte preimage built from the draft's table equals the vector;
  - m=2's signature verifies; a wrong nonce and another member's key do not;
  - the 265-byte response body decodes field by field.
- `v14_2_proposal_v2`:
  - the kind-1 message decodes with `decode_message` and re-encodes byte for byte;
  - both justifies verify;
  - the node's own `proposal_signing_message` equals the v1.3 preimage;
  - the 264-byte V2 preimage built from the draft's table equals the vector, with A and with B;
  - the V2 signature verifies with A and not with B;
  - a v1.3 signature does not verify under V2.
- `v14_3_failed_aggregate_cache_keys`:
  - all five cache keys in the file (3 in item 3 and 2 for the item-2 justifies) equal keccak of the draft's key layout;
  - `aggregate_ok` matches the node's aggregate check.

Result: no mismatch. n42-26's codec, domains and BLS read every vector exactly as rs wrote them.

`crates/n42-chainspec/tests/profile1_am39.rs::a_profile_2_genesis_is_refused` checks three geneses, at parse and at start:
- `n42Profile: 2` with the v1 digest is refused with "config.n42Profile 2 is not implemented";
- `n42Profile: 2` with a digest of a version-2 pre-image is refused the same way;
- `n42Profile: 1` with a version-2 digest in extraData is refused, because extraData is not the config's digest.

The code is the same as in 1e35881: main 8bd829b only adds devlog-219 on top of it.

## What n42-26 cannot do as written (reported to n42-58)

1. **V14-3 peer outcome.** The ruling makes a failed QC against a known set a GossipSub `Reject`. n42-26's gossip validation (AM36, `profile1_h2_verdict`) checks only field ranges and staleness. Aggregate checks run later in the consensus engine, after the message was accepted and forwarded. To Reject at gossip, the BLS check has to move into the validation path, before the verdict, with the validator set available to the network task. That is doable, but it is a structural change, not a cache.
2. **V14-2 needs Profile 2.** n42-26 has no Profile 2 (no AM40 set changes, no epoch field). The ProposalV2 preimage is easy to build, but nothing can activate it until Profile 2 exists.
3. **V14-1 and legacy mode.** On a legacy genesis, n42-26 still votes at floor 0 from a fresh datadir. Abstaining in every mode is a behaviour change for legacy chains. The operator knob is the env var `N42_CONSENSUS_VOTE_FLOOR`; n42-26 has no CLI flag of its own.

## Status

- [x] Vector tests, the Profile-2 refusal test, clippy
- [ ] PR (owner's go)

## Coordinator rulings on this review (n42-58, 2026-11-30)

- (a) and (b): accepted.
- c1: "Reject at gossip" for a failed embedded QC is a SHOULD in v1.4. The MUST is that a failed aggregate is never acted on: never adopted, voted on or used as a certificate. n42-26's accept-then-drop in the engine meets the MUST. Moving the BLS check into gossip validation is an n42-26 structural item on the v1.5 list. No change now.
- c2: V14-2 activates with Profile 2, and n42-26 implements it when it builds Profile 2. Review note: n42-26's leader fills justify, prepare_qc and tx_root_hash once, when it builds the proposal (`protocol/proposal.rs`), and `h2_bridge` copies them unchanged. Nothing is mutated after signing, so binding them in the V2 preimage costs n42-26 nothing.
- c3: legacy (non-P1) geneses are outside v1.4. They keep floor 0 from a fresh datadir. Approved direction: keep `N42_CONSENSUS_VOTE_FLOOR` and add `--consensus.vote-floor` as an alias. It is on the n42-26 v1.4 list.
- rs is asked to add the bytes of the swapped-certificate and low-certificate V14-1 refusals to the vectors. Once they land, replace the flag checks here with byte checks.

## v1.4 list (n42-26)

- [ ] `--consensus.vote-floor` CLI alias for `N42_CONSENSUS_VOTE_FLOOR`
- [ ] V14-1 view report (req/resp on the gov5 stack), after adoption
- [ ] V14-3 failed-aggregate cache
- [ ] Byte checks for the two V14-1 refusals when rs publishes them
- [ ] Journal replay: skip non-canonical records at or below the committed height, at debug level (from mxv131)
- v1.5: BLS check of embedded QCs in gossip validation (Reject at gossip)

## Correction to ruling 1 (n42-58, later on 2026-11-30)

- The V14-1 floor is always W0 + 2, also when W0 = 0 (genesis only), so the floor is then 2. rs showed that otherwise a correct key could vote twice in view 1. The genesis QC still counts as a valid certificate.
- Floor 0 only comes from the operator knob, for a key that has never signed.
- rs is posting a new draft head with changed V14-1/V14-2 vectors (kind 8, `N42VIEWRPT`, an explicit `changes_hash`). Re-check them after the box window (after 00:10). The fixture and the preimage builders in `v14_draft_vectors.rs` follow the new head then.

## Re-check on draft schema 1 (rs f9a59cc6e)

rs's second head adds gov5's review and n42-58's round-2/3 rulings. V14-1 and V14-2 changed; V14-3 is byte-identical. The fixture is replaced (sha256 b18640d9…dff7), and `v14_draft_vectors.rs` is rewritten to read the draft as a client would:

- V14-1: the test decodes every reply body with the draft's layout (tag `N42VIEWRPT`, an explicit changes_hash, the 130-byte preimage, the cap of 1,438 bytes). It then runs the requester's checks 1-5 in order (layout, member, signature over the round nonce, certificate, bound `cert.view + 1 >= v_m`), and compares the result for **all 20 entries**: 5 accepts with their W0 candidate, 15 refusals with the same reason class as the generator. They include:
  - the genesis QC;
  - a TC with a genesis HighQC;
  - a Commit-domain QC with its changes_hash and with a wrong one;
  - the relabelled TC;
  - a non-zero changes_hash on kind 1;
  - an unknown kind, version 2, truncated, trailing, over the cap;
  - a bitmap padding bit.
  The genesis QC is recognised the way the node's own `h2_bridge` maps it (view 0, zero hash, empty aggregate and bitmap). The bitmap padding refusal is the node's own canonical-bitmap check in `decode_h2_qc`.
- Caps: this node's encoder gives 662 bytes for a QC and 1,292 for a TC at 4,096 validators, equal to the draft. `MAX_QC`/`MAX_HIGH_TC` admit both.
- V14-2:
  - the kind-8 message is refused by the v1.3 decoder;
  - its kind-1 part decodes and re-encodes byte for byte, and its trailing `justify_changes_hash` is u32-prefixed;
  - the 296-byte preimage equals the vector with A and with B;
  - the V2 signature verifies with A only;
  - the v1.3 signature is reproduced from sk_3 and survives the justify swap under v1.3, but not under V2.
  The Profile-2 case is also checked: a Commit-domain justify that verifies only with its carried changes_hash, epoch 1, and a signature refused under another `justify_changes_hash`.
- V14-3: unchanged; the 5 keys still match.

To decode a TC this change adds `h2_wire::decode_h2_tc` / `encode_h2_tc`, public wrappers of the existing private codec, the same as `decode_h2_qc`. Nothing else changes in the node.

Result: no mismatch.

Rulings in this head that land on n42-26:
- the floor is always W0 + 2 (2 at genesis);
- round 3, item B: every mode abstains without a journal, so a fresh legacy datadir no longer votes at floor 0. This reverses the earlier ruling c3 above, so it was sent back to n42-58 to confirm.
- `--consensus.vote-floor` as an alias of `N42_CONSENSUS_VOTE_FLOOR`.
All three are v1.4 implementation items and wait for adoption and the owner's go.

## Item B settled (n42-58)

Ruling c3 stands. In v1.4, legacy (non-P1) geneses keep their current behaviour: a fresh datadir votes at floor 0. n42-26 does not implement abstain-without-journal for legacy. Making legacy safe the same way (abstain, or W0 + 2) is on the v1.5 list for the owner, because it changes running legacy chains. rs will fix item B in the draft. The schema-1 re-check (24774b6) is accepted.

Updated n42-26 v1.4 list: the `--consensus.vote-floor` alias; V14-1 (floor W0 + 2 always, on Profile 1); the V14-3 cache; skipping non-canonical journal records. v1.5: the gossip-time BLS check; legacy abstain or W0 + 2 (owner).
