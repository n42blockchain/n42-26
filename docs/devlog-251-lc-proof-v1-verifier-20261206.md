# devlog-251: light client proof v1 verifier in n42-mobile (phone step 1, 2026-12-06)

Phone plan step 1 (`/data/n42-build/lc-phone/plan.md`): `n42_mobile::verify_lc_proof_v1`, a pure library
verifier for n42-rs `docs/spec/LIGHT_CLIENT_PROOF_V1.md` draft 3 (sha256 `1807d176…cff7`). No FFI wiring (step 3).
Numbered 251: 249 is taken twice (PRs #134, #135) and 250 by the step 2 PR (#136).

## Design decision: no network or consensus crate under the phone

The vector run (`/data/n42-build/lc-phone/vectors-n42-26.md`) found every check except the container in
n42-network (`h2_wire`, `sync_v11`), n42-consensus (Rule A, `certifiable_view`, `ValidatorSet`) and
n42-consensus-service (`h2_finality`). Depending on those would pull libp2p, tokio services and reth node crates into
the phone library. Instead the pure helpers moved down into crates n42-mobile already depends on; the old paths
re-export or delegate, so node behaviour is unchanged:

| helper | new home | old path |
| --- | --- | --- |
| `H2QuorumCertificate`, strict `decode_h2_qc`, bitmap shape rule | `n42-primitives::consensus::h2_qc` | `n42_network::h2_wire` re-exports the type; its `decode_qc`/`validate_bitmap` delegate (`H2QcWireError` maps 1:1 onto `H2WireError`) |
| canonical signer indices, quorum signers | `h2_qc::{h2_signer_indices, h2_v4_quorum_signers}` | `h2_finality::canonical_signer_indices` delegates |
| `verify_h2_v4_decide` core (bitmap, quorum, Commit-domain FastAggregateVerify) | `h2_qc::verify_h2_v4_commit_qc` | `verify_h2_v4_decide` keeps its Decide-field, AM34 and Rule A checks, then calls it |
| `verify_h2_v4_sync_anchor` (Vote domain told apart) | `h2_qc::h2_v4_sync_anchor_verdict`, `H2V4AnchorVerdict` | wrapper; the enum is re-exported from `h2_finality` |
| validated signature constructor | `BlsSignature::from_bytes_validated` + `SignatureFormatError` | new |
| `commit_qc/1` payload codec and bounds | `n42-chainspec::profile1::commit_qc::CommitQcPayload` (+ `decode_prefix`) | `n42_network::sync_v11` re-exports it |
| commit-QC chain check, strict Profile-1 decode only | `commit_qc::check_profile1_commit_qc_chain`, `Profile1ChainError` | new (the network's `check_commit_qc_reply` keeps its two-layout decode) |
| strict MarshalV2 account decode | `n42-twig-core::qmdb_compat::decode_gov5_account_value` | `n42-node` `qmdb_read_view::decode_account` delegates (still maps an all-empty leaf to absent) |

The key-set core functions are generic over `K: Borrow<BlsPublicKey>`, so the node passes
`ValidatorSet::all_public_keys()` and the phone its owned pinned keys. n42-mobile's n42 dependencies are unchanged
(n42-primitives, n42-chainspec, n42-twig-core, n42-execution, n42-tx-types, n42-bmt-core); only `sha2` is added as a
dev-dependency. Note: libp2p was already in n42-mobile's graph before this change, through n42-chainspec
(`ValidatorInfo::p2p_peer_id` uses `libp2p::PeerId`); this change adds no new path to it.

Alternatives considered: a new crate (rejected: n42-primitives already holds the H2-v4 signing messages and BLS, and
n42-chainspec holds `Profile1Header`, so a new crate would only re-export them); moving all of `h2_wire` (rejected: its
gossip framing needs the network crate's snappy pool).

## API (`n42_mobile::lc_proof`, re-exported at the crate root)

- `LcProofPins::new(chain_id, genesis_hash, Vec<BlsPublicKey>)` / `from_key_bytes(.., &[[u8; 48]])`: validates every
  key once (subgroup, not the identity), `f = floor((n-1)/3)`, `q = n - f`.
- `verify_lc_proof_v1(bytes, &pins) -> Result<VerifiedLcProof, LcProofError>`.
- `VerifiedLcProof { qc_view, headers: Vec<FinalHeader { hash, header: Profile1Header }>, state: Vec<ProvenState> }`,
  `target()` = the last header. `ProvenState { anchor, anchor_number, address, value: ProvenValue, raw_value }`,
  `ProvenValue::{Account { nonce, balance, code_hash }, Storage { slot, value }}`.
- `LcProofError`: one variant per section 6 tag (`Format(FormatError)`, `RuleA`, `Bitmap`, `Quorum`, `BadSignature`,
  `PrepareDomain`, `Link(Profile1ChainError)`, `State { entry, error: StateError }`); `tag()` returns the string.

## Order of checks (section 4)

1. magic `N42L`, scheme 0x01 (0x00 and any other byte refused), chain_id and G pins: `format`.
2. Rule A (`changes_hash == 0`) before any decoding past the fixed fields: `rule_a`.
3. Strict decode: the `commit_qc/1` payload (`decode_prefix`, at most 256 headers, 64 KiB per header), the QC wire
   (bitmap shape fault `bitmap`, other faults `format`), the bitmap canonical for exactly n (`bitmap`; the empty field
   included), no signer set (`quorum`, spec 4.3, checked before the signature so the identity aggregate of an empty
   set is still `quorum`), the signature point (`format`: length 96, canonical compressed, not the identity, in the
   subgroup), the StateEntry framing (kind 1 or 2) and no trailing bytes.
4. `check_profile1_commit_qc_chain`: QC view in `1..2^64-1` and a non-zero block hash (`format`), at least one header,
   each decoded with `Profile1Header::decode` only (`format`), then `keccak(headers[0]) == qc.block_hash`, parent links
   and contiguous numbers (checked arithmetic), and `view(headers[0]) <= qc.view` (`link`; a header without the N42H
   extra layout is `link`, as the vector expects).
5-7. `verify_h2_v4_commit_qc` with the pinned keys and `q` (`quorum`, `bad_signature`); on a signature failure
   `h2_v4_sync_anchor_verdict` names a Vote-domain quorum `prepare_domain`. Neither is ever accepted.
9. Each state entry: anchor < header_count, `QmdbProof::decode`, active bit, `verify_for_key` under
   `headers[anchor].stateRoot`, then strict MarshalV2 or a 32-byte slot value (`state`).

## Prepare / Finish seam (n42-b2 API ruling, 2026-12-06)

Section 5 is two phases in spec order, and step 1 already fixes the types (`lc_proof/prepare.rs`):

- `prepare_receipt(proof, ReceiptPacket { header_h_rlp, block_hash, transactions }, Option<&LcProofPins>,
  Option<&dyn SigningRecordView>) -> Result<PreparedReceipt, PrepareError>`: `verify_lc_proof_v1` on the proof, the
  target must be header H+1 (number from header H, checked `H+1`), `header(H+1).parentHash == keccak(header H) ==
  packet.block_hash`, the transactions root recomputed from the EIP-2718 bytes equals `header(H).transactionsRoot`,
  then an early record check (`SigningFloor::{Unbounded, Pending, At(f)}`, a different hash at H). It records nothing.
- `PreparedReceipt` has private fields and is built only there; `transactions()` lends the root-checked list
  read-only, the only list the app may execute. `check_receipts_root(self, computed)` (Finish, first part) consumes
  it and returns a `ReceiptAuthorization` (private fields; `signing_message()` is the 72-byte message). Writing the
  durable record and signing from that authorization are step 3 (n42-mobile-ffi). There is no one-shot API.
- Missing pins or record, an empty proof or an empty header give typed `PrepareError`s, never a panic.
- `transactions_root_2718` refuses 0- and 1-byte elements before hashing. No EIP-2718 transaction is that short, and
  for an empty element alloy's ordered trie (the one behind `calculate_transaction_root`) writes a leaf with an empty
  value, while a geth-style trie treats it as a deletion; a test pins alloy's behaviour.
- With this, all 10 rs phone vectors pass through the library (the tx-root pair is no longer pending); only n42-26's
  own POP-DST receipt signer remains for step 3.

## Signature-verification path (for the independent review)

`crates/n42-mobile/src/lc_proof/signature.rs` (three functions) and what it calls:
`BlsSignature::from_bytes_validated` (`n42-primitives/src/bls/keys.rs`), `h2_signer_indices`,
`h2_v4_quorum_signers`, `verify_h2_v4_commit_qc`, `h2_v4_sync_anchor_verdict` (`n42-primitives/src/consensus/h2_qc.rs`),
`commit_signing_message` / `vote_signing_message` (`consensus/h2_v4.rs`) and `AggregateSignature::verify_h2_v4_aggregate`
(`bls/aggregate.rs`, blst `fast_aggregate_verify(sig_groupcheck = true, .., POP DST, ..)`), plus key validation in
`LcProofPins::new`. The validated constructor changes no verification outcome (the aggregate check group-checks the
signature anyway), only the tag a malformed signature gets.

## Tests

- `rs_proof_vectors_all_48_pass_byte_exact`: 48/48, each with its tag; `ok` cases compare final hashes, numbers and
  every state value.
- `rs_phone_vectors_all_10_pass_through_prepare_and_finish`: 10/10 through `prepare_receipt` and
  `check_receipts_root`.
- `rs_receipt_vector_message_and_pop_signature`: message and POP signature pass; n42-26's NUL-DST `sign_receipt`
  printed `PENDING` (step 3).
- Unit tests for each check (pins, framing and pins, every truncation, Rule A first, bitmap shapes and empty bitmap,
  signature encodings, QC sentinels and the view bound, Vote domain, state entries, one-to-one tags) and a test that
  every single-bit flip of `valid_direct` (bits 0 and 7) and `valid_state` (bit 0) is refused.
- New unit tests in n42-primitives (QC wire, signer indices, the commit-QC core and anchor verdict, the validated
  constructor including a point off the subgroup), n42-chainspec (payload prefix decode, strict chain check, overflow
  as a gap) and n42-twig-core (MarshalV2 decode against the encoder and the corrupt-leaf list).
- Vectors: `crates/n42-mobile/testdata/lc_proof_v1/` with `SHA256SUMS` and a provenance README (rs `16b997bd1`).

## Status and next

Step 1 done as a library, including the Prepare half of section 5 and Finish's receipts-root check. Step 3
(n42-mobile-ffi) wires `prepare_receipt` into `n42_verify_and_send`, executes only `PreparedReceipt::transactions()`,
implements `SigningRecordView` on the step 2 record, and after `check_receipts_root` writes the record durably and
signs with the POP DST (the pending receipt part).

## Review follow-up (independent review of #137 at fad4dfb3: no blockers, node behaviour unchanged)

- `VerifiedLcProof` and `FinalHeader` now have private fields and read-only accessors (`qc_view()`, `headers()`,
  `header_count()`, `target()`, `state()`; `hash()`, `header()`), so only `verify_lc_proof_v1` builds them. The
  target is stored as its own field, so `target()` cannot panic; the constructor's empty case returns `format`
  instead of a panic path. A compile_fail doctest checks the privacy.
- `LcProofPins::new` refuses a repeated key (`LcPinsError::DuplicateKey`): it would count twice toward `q`.
- After a Commit-domain failure, only the Vote domain is checked to name `prepare_domain`; the Commit check is no
  longer repeated. A junk proof costs at most two aggregate verifications.
- Docs: the POP trust assumption (pinned keys are not POP-checked; pin the genesis set from the app build); an
  all-empty account leaf is returned as `Account { 0, 0, None }`, the value the node reads as absent (the API does
  not tell empty from absent); Prepare's record check is early only, and in step 3 the durable record API (keyed by
  device key, chain_id and G) must take the `ReceiptAuthorization` and run the floor and equivocation check
  atomically with the fsync, before signing.
- Vectors unchanged (SHA256SUMS verify). n42-mobile: lib 129, doc 3 (compile_fail), clippy clean.
