# devlog-257: phone step 2, durable signed-height record (n42-mobile-ffi)

Date: 2026-12-06. Branch `feat/phone-signed-height-record`, base origin/main 35b99e77.
Plan: `/data/n42-build/lc-phone/plan.md` step 2 (approved by n42-b2). Spec: n42-rs
`docs/spec/LIGHT_CLIENT_PROOF_V1.md` §5 rule 3 (sha256 1807d176…cff7, the version with the tx-root rule).
Numbered 257: 249, 250 (rpc-sealed-header) and 251-256 were taken by concurrent devlogs.

## 1. Design decisions

- **Where.** A new module `crates/n42-mobile-ffi/src/signed_record.rs`; `n42_verify_and_send` calls
  `authorize_and_sign`, which consults the record and only then calls `sign_receipt`. The receipt DST and
  message format are unchanged (step 3).
- **Key.** Before this change the FFI generated a random BLS key on every `n42_verifier_init`, so no key
  outlived the process and a durable record had nothing to bind to. New `n42_verifier_init_with_key(chain_id,
  genesis_hash, secret_key, record_dir)` takes a persistent 32-byte secret key (created once with
  `n42_generate_secret_key`, stored by the app). The legacy init keeps its random key and gets an in-memory
  record (it starts empty: that key has never signed before and dies with the process).
- **Record identity.** `record_id = sha256("N42/phone-signed-height-record/v1" ‖ pubkey 48 ‖ chain_id u64 BE ‖
  G 32)`; file `signed-height-<hex>.rec`. The file also carries pubkey, chain_id and G and is treated as corrupt
  on mismatch, so a copied or renamed file cannot be reused by another key or chain. Genesis is an argument
  because the FFI's chain spec is the dev spec.
- **Policy (monotonic).** Sign (h, hash) only if h > signed_floor and (h > last signed height, or h was signed
  with the same hash). The spec only requires refusing a different hash at a signed height and h <= floor; we
  additionally refuse an unsigned gap below the top, which is what the plan's "h > the recorded height" says and
  what "monotonic" in §5 means. Re-signing the same (h, hash) is an idempotent re-send and needs no write.
- **Durability order.** New height: insert, encode, write `<name>.tmp`, `sync_all`, rename, fsync the directory,
  then sign. On any failure the in-memory state is rolled back and `N42_VERIFY_RECORD_IO` (5) is returned; no
  signature exists. On Apple platforms std's `sync_all` is `F_FULLFSYNC`; a directory-fsync failure there is
  logged, not fatal (APFS rename is atomic).
- **Restored key.** Missing, unreadable or corrupt record with the key present = restored key (§5): the record
  never starts empty. The floor is pending; nothing is signed until it is set once, either by
  `n42_set_signed_floor` (app supplies the highest final height it can establish) or, failing that, to the
  height of the first verified block, which is refused. Only the set floor is ever written, so a crash while
  pending simply repeats the restore. A corrupt file is moved aside (`*.corrupt-<unix_ms>`). Until step 3 the
  phone does not verify finality itself, so "the highest final height it can verify" is approximated by the
  highest height it has seen; after step 4 packets for H only arrive once H+1 is final.
- **Pruning.** Keep 1024 heights; the oldest is dropped by raising signed_floor (only ever refuses more).
- **Concurrency.** The record sits in a `Mutex` in the context; a process-wide set of open record paths stops a
  second context from opening the same file. Cross-process locking is not done (one app process).
- Alternatives considered: SQLite/key-value store (extra dependency, nothing gained for ~40 KB); append-only
  log (needs compaction and torn-tail handling; the whole-file atomic replace is simpler at this size);
  auto-floor at init from nothing (impossible: there is no height to use before a packet arrives).

## 2. Implementation

- `signed_record.rs`: `RecordKey`, `Floor {Unbounded, Pending, At}`, `SignedHeightRecord::{ephemeral, open,
  authorize, set_restore_floor, info_json}`, `encode`/`decode`. File format v1:
  `magic "N42SHR"00 01 ‖ pubkey 48 ‖ chain_id u64 LE ‖ G 32 ‖ floor u64 LE ‖ count u32 LE ‖ count×(height u64
  LE ‖ hash 32) ‖ sha256(prefix) 32`.
- `lib.rs`: `new_context` factored out of `n42_verifier_init`; new `n42_generate_secret_key`,
  `n42_verifier_init_with_key`, `n42_set_signed_floor`, `n42_signed_record_info`; error codes 4/5 (verify) and
  -6/-7 (record management). A refusal counts as a failure in the stats.
- `android.rs`: `nativeInitWithKey`, `nativeGenerateSecretKey`, `nativeSetSignedFloor`,
  `nativeSignedRecordInfo`; Kotlin `N42Verifier.createWithKey/generateSecretKey/setSignedFloor/signedRecordInfo`.
- Docs: `include/n42_mobile.h` (normative API text), `src/ios.rs` (Swift usage, codes), new SDK doc
  `crates/n42-mobile-ffi/README.md`.

## 3. Problems

- `android.rs` only compiles for Android and the Android target is not installed here. Checked by temporarily
  compiling the module and the `jni` dependency on the host (`cfg(unix)`), clippy clean, then reverted.
- Crash test: a real abort, not a simulated drop. The unit test re-executes its own test binary with an env var;
  the child records height 101 and calls `std::process::abort()` before any send; the parent reopens the record.
- The in-use guard was first keyed by record id, which made parallel unit tests using the same synthetic key in
  different temp dirs collide; it is keyed by the canonical file path.

## 4. Status

- [x] Record keyed per (key, chain_id, G); second key/chain/genesis independent
- [x] Durable write before the signature; atomic temp+fsync+rename+dir fsync
- [x] Restored-key case (missing/unreadable/corrupt) sets the floor once; never starts empty
- [x] Tests: crash between write and send, independence, restored key, corrupt record, atomic write, pruning
- [x] C/JNI exposure, legacy `n42_verifier_init` kept; SDK doc
- Tests: n42-mobile-ffi lib 66 (19 new: 13 in `signed_record`, 6 FFI), twig_rpc_e2e 0+1 ignored; n42-mobile
  lib 109, sbmt_rpc_e2e 0+1 ignored. Clippy `-D warnings` clean on both crates.

## 5. Next

- Step 3: verify path; the floor for a restored key comes from a verified final height (H+1 proof) instead of
  the first packet; receipt DST moves to the POP DST on Profile-1 builds.
- The mobile-sim and the sample apps still use the legacy init; switch them to `init_with_key` with step 4.
