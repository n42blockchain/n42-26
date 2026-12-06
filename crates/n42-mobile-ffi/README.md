# n42-mobile-ffi: N42 phone verifier SDK

C ABI (`include/n42_mobile.h`, iOS via a bridging header) and JNI (`com.n42.verifier.N42Verifier`,
Android) bindings for the N42 phone verifier. The header is the reference for every function; this page
states the rules an app integrator must know.

## Lifecycle

| Step | C | Kotlin |
|------|---|--------|
| Create key once, store it in secure storage | `n42_generate_secret_key` | `N42Verifier.generateSecretKey()` |
| Open a verifier with that key and its record | `n42_verifier_init_with_key` | `N42Verifier.createWithKey(...)` |
| Legacy: random key per start, in-memory record | `n42_verifier_init` | `N42Verifier.create(...)` |
| Connect, poll, verify and send | `n42_connect`, `n42_poll_packet`, `n42_verify_and_send` | `connect`, `pollPacket`, `verifyAndSend` |
| Restored key: set the floor once | `n42_set_signed_floor` | `setSignedFloor(floor)` |
| Record summary (JSON) | `n42_signed_record_info` | `signedRecordInfo()` |
| Release | `n42_verifier_free` | `destroy()` |

`n42_verifier_init` is unchanged and remains supported. Its key is new on every start and never signed
before, so its record lives in memory and starts empty; it still refuses a second hash at a height within
the session.

## Signed-height record (Light client proof v1, section 5 rule 3)

The phone keeps a durable, monotonic record per (device key, `chain_id`, genesis hash G) of the block hash
it signed at each height above `signed_floor`.

**Signing rule.** `n42_verify_and_send` signs the receipt of block (height `h`, hash) only if

- `h > signed_floor`, and
- `h` is above every height already signed, or `h` was signed before with the same hash (an idempotent
  re-send, for example after a crash between the record write and the send).

A different hash at a signed height, a height `<= signed_floor`, and an unsigned height below the last
signed one are refused with `N42_VERIFY_RECORD_REFUSED` (4). For a new height the record is written
durably (temp file, `fsync`, rename, `fsync` of the directory) **before** the signature is computed or
sent; if that write fails the call returns `N42_VERIFY_RECORD_IO` (5) and nothing is signed. The newest
1024 heights are kept; older ones are pruned by raising `signed_floor`, which only refuses more.

**Record identity.** The file is `<record_dir>/signed-height-<hex(record_id)>.rec`, with

```text
record_id = sha256("N42/phone-signed-height-record/v1" ‖ pubkey 48 ‖ chain_id u64 big-endian ‖ G 32)
```

A second key, a second chain or another genesis uses a different record and cannot share or reset this
one. The file also carries the key, `chain_id` and G and is refused if they do not match. Opening the same
record twice in one process fails (`n42_verifier_init_with_key` returns NULL).

**File format (version 1).**

```text
magic "N42SHR" 00 01 (8) ‖ pubkey (48) ‖ chain_id u64 LE ‖ G (32) ‖ signed_floor u64 LE ‖ count u32 LE
‖ count × (height u64 LE ‖ block_hash 32)   heights strictly ascending, all > signed_floor, count <= 1024
‖ sha256(all preceding bytes) (32)
```

**Restored key.** If the record is missing, unreadable, or corrupt (bad checksum, length, magic, binding
or ordering; the file is moved aside as `*.corrupt-<unix_ms>`) while the key is present, the key is treated
as restored or newly installed. The record never starts empty: nothing is signed until `signed_floor` is
set, once, and then only heights above it are signed. The app sets it with `n42_set_signed_floor` to the
highest final height it can establish at restore time. If the app does not, the height of the first
verified block becomes the floor and that block is not signed. A floor that is already set cannot be
changed (`N42_ERR_RECORD_STATE`, -6). Until the phone verifies finality itself (phone step 3), the first
verified block is the highest height the phone knows.

**Integration notes.**

- Keep the record in an app-private directory **excluded from backup and restore**
  (Android `Context.noBackupFilesDir`; iOS Application Support with `isExcludedFromBackup`). Restoring an
  old copy of a record would let the phone forget heights it signed later.
- Use one context per key at a time, in one process.
- Moving the key to a new device without its record is the restored-key case above.

## Error codes

See the enum at the top of `include/n42_mobile.h`. Record-related: `-6` record state, `-7` record I/O
(management calls); `4` refused, `5` record write failed (`n42_verify_and_send`, nothing signed).

Receipt message format and DST are unchanged by the record (they change in phone step 3).
