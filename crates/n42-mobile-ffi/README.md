# n42-mobile-ffi: N42 phone verifier SDK

C ABI (`include/n42_mobile.h`, iOS via a bridging header) and JNI (`com.n42.verifier.N42Verifier`,
Android) bindings for the N42 phone verifier. The header is the reference for every function; this page
states the rules an app integrator must know.

## Lifecycle

| Step | C | Kotlin |
|------|---|--------|
| Create key once, store it in secure storage | `n42_generate_secret_key` | `N42Verifier.generateSecretKey()` |
| Open a verifier with that key and its record | `n42_verifier_init_with_key` (`_ex`: with an error code) | `N42Verifier.createWithKey(...)` |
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
and the digest of the signed message at each height above `signed_floor`.

**Signing rule.** `n42_verify_and_send` signs the receipt of block (height `h`, hash) only if

- `h > signed_floor`, and
- `h` is above every height already signed, or the identical message was signed at `h` before (an
  idempotent re-send, for example after a crash between the record write and the send). The message is
  `block_hash ‖ number ‖ computed receipts root`; the record stores its sha256, so the same hash with
  another receipts root is a second message and is refused.

For V1 packets the height is the header's number, and a packet whose `block_number` field differs from its
header is rejected (`N42_VERIFY_EXEC_ERROR`, 2).

A different hash or message at a signed height, a height `<= signed_floor`, and an unsigned height below the
last signed one are refused with `N42_VERIFY_RECORD_REFUSED` (4). For a new height the record is written
durably (temp file, `fsync`, rename, `fsync` of the directory) **before** the signature is computed or
sent; if that write fails the call returns `N42_VERIFY_RECORD_IO` (5) and nothing is signed. The newest
1024 heights are kept; older ones are pruned by raising `signed_floor`, which only refuses more.

**Record identity.** The file is `<record_dir>/signed-height-<hex(record_id)>.rec`, with

```text
record_id = sha256("N42/phone-signed-height-record/v1" ‖ pubkey 48 ‖ chain_id u64 big-endian ‖ G 32)
```

A second key, a second chain or another genesis uses a different record and cannot share or reset this
one. The file also carries the key, `chain_id` and G and is refused if they do not match.

**One context per record.** A second open of a record that is already open fails
(`n42_verifier_init_with_key` returns NULL; the `_ex` variant reports `N42_ERR_RECORD_STATE`, -6):

- in one process, by record id, whatever `record_dir` the second call names;
- across processes on the same directory, by an exclusive `flock` on `signed-height-<id>.rec.lock`, held
  while the context lives (a filesystem without file locks fails the open). The library calls `flock(2)`
  directly; Rust's `File::try_lock` is not implemented for Android.

**Not detected:** two processes that use two different directories for the same key (for example an app
and its extension with separate containers). Each would keep its own record. Always use one directory per
key.

**File format (version 2).**

```text
magic "N42SHR" 00 02 (8) ‖ pubkey (48) ‖ chain_id u64 LE ‖ G (32) ‖ signed_floor u64 LE ‖ count u32 LE
‖ count × (height u64 LE ‖ block_hash 32 ‖ message_digest 32)
      heights strictly ascending, all > signed_floor, count <= 1024
‖ sha256(all preceding bytes) (32)
```

`message_digest = sha256(block_hash 32 ‖ number u64 LE ‖ computed_receipts_root 32)`, the exact bytes the
receipt signature covers. Version 1 (entries without the digest) was never released; a version 1 file is
handled as a corrupt record.

**Restored key (record missing).** If there is no record while the key is present, the key is treated as
restored or newly installed. The record never starts empty: nothing is signed until `signed_floor` is set,
once, and then only heights above it are signed. A floor that is already set cannot be changed
(`N42_ERR_RECORD_STATE`, -6).

**Corrupt record.** If the record is present but does not decode (bad checksum, length, magic, binding or
ordering), it is moved aside as `*.corrupt-<unix_ms>`. A corrupt record means the key certainly signed
before, so the first verified block does **not** set the floor: `n42_verify_and_send` returns
`N42_VERIFY_FLOOR_REQUIRED` (6) and signs nothing until the app calls `n42_set_signed_floor`
(`floor_required: true` in `n42_signed_record_info`). The floor then becomes the larger of the value
passed and `salvaged_min_floor`, the highest height still readable in the damaged file (its floor and its
leading well-formed entries; a damaged height can only raise the floor). The requirement survives a
restart: while a `*.corrupt-*` file exists and there is no record, the open reports `load: "corrupt"`.
The `*.corrupt-*` files are not removed by the library.

**Do not delete a `*.corrupt-*` file before a floor is set.** That file is what keeps the requirement
across restarts. Removing it while there is no record turns the state back into "record missing"
(`load: "missing"`), where the first verified block sets the floor, at a height that comes from the hub
and may be below heights this key already signed. Deleting it is therefore an explicit decision to fall
back to the missing-record rule, not a clean-up step. Once `n42_set_signed_floor` has returned 0 the
record exists and the copy is only kept for inspection.

**Read `salvaged_min_floor` before setting the floor.** The salvaged height is read from the damaged
file without a checksum, so a flipped bit can make it far too large. The floor is never set below it:
with an implausible `salvaged_min_floor` (for example near 2^63), `n42_set_signed_floor` returns 0, the
floor becomes that value, it cannot be set again (-6), and the key never signs another height. The app
reads `n42_signed_record_info` first and compares `salvaged_min_floor` with the chain tip. If it is
implausible, it does not call `n42_set_signed_floor`; the remedy is a new key (a new registration), or
removing the corrupt copies as the deliberate act described above. Removing them takes effect at the next
open, and every `*.corrupt-*` copy counts (the salvaged height is the highest over all of them). After the
call the record exists with that floor, and removing the copies no longer helps. A damaged height can raise the floor, up to disabling the key, and never lower it;
that direction is intended.

**Newer format.** An intact record with an unknown format version (for example after an app downgrade)
fails the init with `N42_ERR_RECORD_VERSION` (-10) and is left untouched.

**Which floor.** The floor passed to `n42_set_signed_floor` must be **at least the highest height this
key has ever seen or signed a receipt for. It is NOT the highest final height.** The phone signs before
finality, so it may have signed heights above the last final one; a floor at the final height would let
it sign a second hash at those heights. If the app cannot know the highest height the key has signed, it
passes the current chain tip or higher. If the app sets nothing and the record was missing (not corrupt),
the height of the first verified block becomes the floor and that block is not signed; that height comes
from the hub and is not authenticated yet. This stays the app's responsibility until the phone verifies finality itself (phone steps 3 and 4).

**Unreadable record.** A record file that is present but cannot be read (any read error other than "not
found": iOS before the first unlock after a reboot, `EACCES`, `EIO`), or anything at the record path that
is not a regular file (a directory, a symlink, even a dangling one), is **not** the restored-key case.
The init fails (`N42_ERR_RECORD_IO`, -7, from the `_ex` variant) and the file is left untouched. Retry the
init later; do not delete the record and do not fall back to another directory.

**Known limits until phone step 3.**

- Heights are not authenticated by finality. A hub can have the phone record one valid block labelled with
  a very large height; every lower height is then refused for good (the only way out is the restored-key
  path). No bound on the jump above the last signed height is enforced: the phone has no trusted clock or
  slot time to derive one from, and a phone that was offline legitimately jumps far.
- The signature does not yet bind the chain; records are per chain, the signed message is not.
- There is one copy of the record: a single corruption discards its entries (corrupt-record case above).
- A first packet fixes the height: if a hub sends header H with wrong transactions, the phone signs its
  own computed receipts root for H, and the correct packet for H is then refused (4). One height is lost
  per such packet. The computed root is not compared with the header's before signing.

**Integration notes.**

- Keep the record in an app-private directory **excluded from backup and restore**
  (Android `Context.noBackupFilesDir`; iOS Application Support with `isExcludedFromBackup`). Restoring an
  old copy of a record would let the phone forget heights it signed later.
- Use one context per key at a time, and always the same record directory for that key.
- Moving the key to a new device without its record is the restored-key case above.

## Error codes

See the enum at the top of `include/n42_mobile.h`. Record-related: `-6` record state (floor already set,
record already open), `-7` record I/O (including a present but unreadable record), `-8` invalid key, `-9`
internal, `-10` newer record format (management calls and `n42_verifier_init_with_key_ex`); `6` corrupt
record needs `n42_set_signed_floor`; `4` refused, `5` record write failed (`n42_verify_and_send`, nothing signed).

Receipt message format and DST are unchanged by the record (they change in phone step 3).
