# devlog-265: phone step 2, durable signed-height record (n42-mobile-ffi)

Date: 2026-12-06; review fixes 2026-12-09 (sections 6 and 7). Branch `feat/phone-signed-height-record`, cut from
origin/main 35b99e77; main was merged in again at a0849998 (main 5638e8a8).
Plan: `/data/n42-build/lc-phone/plan.md` step 2 (approved by n42-b2). Spec: n42-rs
`docs/spec/LIGHT_CLIENT_PROOF_V1.md` §5 rule 3 (sha256 1807d176…cff7, the version with the tx-root rule).
Numbered 265: first filed as 250, then 257; renumbered at a0849998 because main uses 257 for PR #146 and
263/264 belong to PRs #154/#155.

Sections 1 to 5 are the record as first written. Where section 6 changed something, the item is marked
"(changed, section 6)"; sections 6 and 7 are the current state (section 7 where they differ).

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
- **Restored key (changed, section 6: an unreadable record now fails the open; the floor text is corrected).**
  Missing, unreadable or corrupt record with the key present = restored key (§5): the record
  never starts empty. The floor is pending; nothing is signed until it is set once, either by
  `n42_set_signed_floor` (app supplies the highest final height it can establish) or, failing that, to the
  height of the first verified block, which is refused. Only the set floor is ever written, so a crash while
  pending simply repeats the restore. A corrupt file is moved aside (`*.corrupt-<unix_ms>`). Until step 3 the
  phone does not verify finality itself, so "the highest final height it can verify" is approximated by the
  highest height it has seen; after step 4 packets for H only arrive once H+1 is final.
- **Pruning.** Keep 1024 heights; the oldest is dropped by raising signed_floor (only ever refuses more).
- **Concurrency (changed, section 6: guard keyed by record id, plus a lock file).** The record sits in a `Mutex` in the context; a process-wide set of open record paths stops a
  second context from opening the same file. Cross-process locking is not done (one app process).
- Alternatives considered: SQLite/key-value store (extra dependency, nothing gained for ~40 KB); append-only
  log (needs compaction and torn-tail handling; the whole-file atomic replace is simpler at this size);
  auto-floor at init from nothing (impossible: there is no height to use before a packet arrives).

## 2. Implementation

- `signed_record.rs`: `RecordKey`, `Floor {Unbounded, Pending, At}`, `SignedHeightRecord::{ephemeral, open,
  authorize, set_restore_floor, info_json}`, `encode`/`decode`. File format v1 (replaced by v2, section 6):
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
- Tests at the first filing (a5f6a7ca, base 35b99e77): n42-mobile-ffi lib 66 (19 new: 13 in
  `signed_record`, 6 FFI), twig_rpc_e2e 0+1 ignored; n42-mobile lib 109, sbmt_rpc_e2e 0+1 ignored. After the
  merge of main at a0849998: n42-mobile lib 129 (main added tests), n42-mobile-ffi lib 66. Current counts are
  in section 6. Clippy `-D warnings` clean on both crates.

## 5. Next

- Step 3: verify path; the floor for a restored key comes from a verified final height (H+1 proof) instead of
  the first packet; receipt DST moves to the POP DST on Profile-1 builds.
- The mobile-sim and the sample apps still use the legacy init; switch them to `init_with_key` with step 4.

## 6. Review fixes (2026-12-09)

Independent review: `/data/n42-build/audit-notes/n42-26-pr136-review-a5f6a7ca.md` (verdict: changes
requested, small; the validator node is not touched). Fixed on the branch on top of a0849998.

**No deployed records exist.** The new init is opt-in and nothing calls it yet (mobile-sim and the sample
apps use the legacy init), so the file format could still change without a migration.

- **H1, unreadable record.** `SignedHeightRecord::open` returned `Pending` for any read error. A record that
  was intact but out of reach (iOS before first unlock, EACCES, EIO) was then replaced by the first write,
  and heights already signed could be signed with another hash. Now only `NotFound` and a file that fails
  to decode (checksum, length, magic, binding, ordering) are the restored-key case. Any other read error
  fails the open with `RecordError::Unreadable`; the file is not touched and not moved aside.
  `LoadOutcome::Unreadable` is gone. The wrong test `unreadable_record_is_restored_key_case` is replaced by
  `unreadable_record_fails_open_and_keeps_every_entry` (the review's probe: 1000..1010 signed, file made
  unreadable, open fails twice, bytes unchanged, then 1005 and 1006 with another hash are refused) and by
  the same probe through the FFI.
- **M1, V1 height.** `n42_verify_and_send` took `block_number` from the V1 packet field, which
  `verify_block` never compares with the header. New `v1_block_number` decodes the header and requires
  `packet.block_number == header.number` (else code 2, nothing recorded); the recorded and signed number is
  the header's. No bound on the jump above the last signed height was added: the phone has no trusted clock
  or slot time to derive one from, and a phone that was offline legitimately jumps far. A self-made header
  with any number still passes until step 3; listed as open below.
- **M2, full message in the record.** The record stored (height, hash) while the signature covers
  `block_hash ‖ number ‖ computed_receipts_root`, so the same header with other transactions could be signed
  twice. Each entry now also stores `sha256` of the exact signed message, and a recorded height is re-signed
  only for the identical message (`RecordError::MessageMismatch`, code 4 otherwise). **File format version 2**
  (`"N42SHR" 00 02`, entry = `height u64 LE ‖ block_hash 32 ‖ message_digest 32`, 72 bytes). Version 1 was
  never released; a v1 file fails the magic check and is handled as corrupt. The digest was chosen over the
  bare receipts root so that the record keeps binding the whole message when step 3 changes its layout.
  `n42_signed_record_info` reports `format_version`.
- **M3, one context per record.** The in-process guard is keyed by record id again (the unit tests now use
  a distinct key each), so one key cannot be opened through two directories. An exclusive `flock`
  (`File::try_lock`) on `signed-height-<id>.rec.lock` is held for the life of the record, so a second
  process on the same directory is refused. A filesystem without lock support fails the open. The lock is
  released with an explicit unlock on drop, not by the close alone: the suite's crash test forks a child,
  and between `fork` and `exec` the child holds a copy of every descriptor, which kept a just-dropped
  record locked and made an immediate reopen fail now and then (2 of 9 runs before the change). **Limit:** two
  processes using two different directories for one key cannot be caught by a file lock; documented in the
  README and the header. (`File::try_lock` does not work on Android: replaced in section 7.)
- **M4, floor of a restored key.** README, header, Kotlin, Swift notes and the Rust docs now say the floor
  must be at least the highest height the key has ever seen or signed, NOT the highest final height (the
  phone signs before finality), and that the first-block fallback is a hub-chosen height.
- **L1.** JNI `nativeSetSignedFloor` refuses a negative floor with -1 (it was cast to u64).
- **L2.** The directory is canonicalized once; record, temp and lock paths and the directory fsync all use it.
- **L3.** New `n42_verifier_init_with_key_ex(..., int* out_err)`: 0, -1, -6 (record already open), -7 (I/O,
  including an unreadable record), -8 `N42_ERR_INVALID_KEY`, -9 `N42_ERR_INTERNAL`. The old function keeps
  its signature and calls the new one. No JNI variant yet (`nativeInitWithKey` still returns 0 on failure).
- **Not changed:** L4 (mutex poisoning; no panic path between insert and persist today), L5 (whole-file
  rewrite per height, fine at 8 s slots), L7 (key zeroing may be optimized away).
- **New dependencies of n42-mobile-ffi:** `alloy-consensus` and `alloy-rlp` (workspace versions, already in
  the graph) for the header decode. `android.rs` was not recompiled on the host this time (the change is
  one early return).

Tests added: unreadable record at record level and through the FFI; non-NotFound read error; message
mismatch (record and FFI, across a restart); one key through two directories (record and FFI); lock file
held elsewhere; canonical paths; a v1 file; `_ex` error codes; two threads signing through one context with
different hashes at 48 heights (no height signed twice; the durable record agrees); `v1_block_number`; a V1
packet end to end through `n42_verify_and_send` (labels 2^64-1 and 8 on a header at 7 give code 2 and no
entry; the right label verifies, records height 7 and signs).

Counts: n42-mobile-ffi lib 79 passed (was 66: one wrong test removed, 14 added; 19 in `signed_record`,
13 record tests through the FFI), twig_rpc_e2e 0+1 ignored; n42-mobile lib 129, doc tests 3, sbmt_rpc_e2e
0+1 ignored. The n42-mobile-ffi suite was run 26 times in a row without a failure after the lock-release
change. Clippy `-D warnings` clean on both crates, all targets.

**Open for step 3 (not fixed here):**

- Finality-authenticated heights. Until the phone checks the H+1 proof before the record write, a hub can
  make it record one valid block with a huge self-made header number and so disable the key for good, or
  pick a low floor for a restored key. No jump bound is enforced.
- Chain binding in the signature (L6): records are per chain, the signed message is not.
- A/B record copies, so that one corruption does not discard the whole record.
- The record should take main's `ReceiptAuthorization` (step-1 seam in `n42-mobile` `prepare.rs`) instead
  of raw values; a JNI variant of the `_ex` init.

## 7. Second review round (2026-12-09)

Re-review of 841b2c7a: `/data/n42-build/audit-notes/n42-26-pr136-review-841b2c7a.md` (verdict: fix N1, then
merge; H1, M1-M3 and L1-L3 confirmed by mutation).

- **N1, the lock did not work on Android.** Section 6 used `std::fs::File::try_lock`/`unlock`. Rust std
  1.97.1 implements them with `flock` for Linux, the BSDs and Apple targets only; for
  `target_os = "android"` they are a stub that returns `Unsupported`. The open therefore failed with -7 on
  every Android device, every time (fail closed, but the persistent-key API was dead there). Host tests
  cannot see this. New module `src/file_lock.rs` calls `libc::flock(fd, LOCK_EX | LOCK_NB)` and `LOCK_UN`
  under `cfg(unix)` (bionic has `flock`; `EINTR` is retried, any other error fails the open); other
  platforms get `Unsupported` and fail closed. New dependency `libc = "0.2"` under `cfg(unix)` (0.2.191,
  already in the lock file).
- **N3, non-regular file at the record path.** `fs::symlink_metadata` is checked first. Anything present
  that is not a regular file (a directory, a symlink, even a dangling one, which `fs::read` reports as
  "not found") fails the open with `Unreadable` and is left alone. A file that vanishes between the check
  and the read is refused too.
- **N2, corrupt record.** New state `Floor::Required { min }`. A record that is present but does not
  decode no longer takes the first packet's height as its floor: `authorize` returns
  `RecordError::FloorRequired` (`n42_verify_and_send` code 6, `N42_VERIFY_FLOOR_REQUIRED`) until
  `n42_set_signed_floor` is called. Only a missing record keeps the first-packet rule. `min` is salvaged
  from the damaged file when its 108-byte header still has the right magic, key, chain and genesis: the
  stored floor and the heights of the leading complete, ascending entries. `set_restore_floor` uses
  `max(floor, min)`. The checksum did not hold, so `min` is only a lower bound; a damaged height can raise
  the floor (up to disabling the key), never lower it. That direction was chosen on purpose.
  The requirement survives a restart: the corrupt file was moved aside, so the next open finds no record;
  it then looks for `<name>.corrupt-*` files and, if there is one, opens as `Required` again (salvaging
  from them). Once a floor is set the record exists and loads normally. A later loss of the record with an
  old `*.corrupt-*` file still present also asks for an explicit floor (conservative).
  `n42_signed_record_info` gained `floor_required` and `salvaged_min_floor`.
- **N4, newer format version.** A file with the `N42SHR` prefix, a valid checksum and a version other than
  1 or 2 fails the open with `RecordError::UnsupportedVersion` (-10, `N42_ERR_RECORD_VERSION`) and is not
  moved. Version 1 stays "corrupt" (no deployed records).
- **N5, JNI reason.** `nativeInitWithKey` now calls the `_ex` init and keeps the code in a thread-local;
  new `nativeLastInitError()` / Kotlin `N42Verifier.lastInitError()`. A thread-local was chosen over an
  out array to keep the existing JNI signature.
- **N6.** `ios.rs` code table: -8, -9, -10 and 6 added; -6 and -7 lines completed.
- **N9** is now stated in the README (a first bad packet fixes the height). **Not changed:** N7 (a `flock`
  that is accepted but not enforced), N8 (explicit unlock in a forked child without `exec`), N10
  (`*.corrupt-*` files are never removed), and L4, L5, L6, L7 from the first review.

**What was and was not compiled for Android.** `rustup target add aarch64-linux-android` (toolchain
1.97.1) succeeded. `cargo check -p n42-mobile-ffi --target aarch64-linux-android --lib` does **not** run
on this host: it stops in the build script of `secp256k1-sys` (v0.10.1, v0.11.0, v0.14.1) with
`cc-rs: failed to find tool "aarch64-linux-android-clang"`. No Android NDK is installed, so the crate as a
whole has still never been compiled for Android. What was done instead: a scratch crate outside the repo
includes the real `src/android.rs` and `src/file_lock.rs` by path, with stub functions whose signatures
are copied mechanically from `lib.rs`, and real `jni` 0.22.4 and `libc`. For
`--target aarch64-linux-android`, `cargo clippy --lib -- -D warnings` on it is clean. This type-checks the
whole JNI module (including L1 and N5) and the lock code against the Android target for the first time.
It does not prove that the rest of the crate builds for Android, and nothing was executed on a device.

Tests added: corrupt record needs an explicit floor (five kinds of damage, with restart, record level;
the review's one-byte truncation through the FFI with code 6); salvage bounds; dangling symlink and a
symlink to a file; unknown version (record level and FFI, -10). The lock tests use `file_lock`.

Counts: n42-mobile-ffi lib 84 passed (22 in `signed_record`, 15 record tests through the FFI), run 11 times
in a row without a failure; twig_rpc_e2e 0+1 ignored; n42-mobile lib 129, doc tests 3, sbmt_rpc_e2e 0+1
ignored. Clippy `-D warnings` clean on both crates, all targets (host).

**Open for step 3:** as in section 6 (finality-authenticated heights, chain binding L6, A/B copies, the
`ReceiptAuthorization` seam), plus a full Android build of the crate with the NDK, and N7, N8, N10.
