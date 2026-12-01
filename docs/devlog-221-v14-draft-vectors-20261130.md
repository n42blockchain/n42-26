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
