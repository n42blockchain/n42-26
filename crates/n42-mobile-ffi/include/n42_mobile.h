#ifndef N42_MOBILE_H
#define N42_MOBILE_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Error codes returned by FFI functions.
 *
 * Negative values indicate errors; zero indicates success; positive values
 * are function-specific status codes (see n42_verify_and_send).
 */
enum {
    N42_OK                    =  0,
    N42_ERR_INVALID_INPUT     = -1,  /* null pointer, empty data */
    N42_ERR_NOT_CONNECTED     = -2,  /* no active QUIC connection */
    N42_ERR_BUFFER_TOO_SMALL  = -3,  /* output buffer insufficient */
    N42_ERR_INVALID_CERT_HASH = -4,  /* cert_hash_len != 0 and != 32 */
    N42_ERR_CONNECT_FAILED    = -5,  /* QUIC connection establishment failed */
    N42_ERR_RECORD_STATE      = -6,  /* signed_floor already set / not a restored key /
                                        record already open */
    N42_ERR_RECORD_IO         = -7,  /* signed-height record could not be written, or is
                                        present but unreadable (nothing was changed) */
    N42_ERR_INVALID_KEY       = -8,  /* not a valid BLS secret key */
    N42_ERR_INTERNAL          = -9,  /* runtime could not be created */
    N42_ERR_RECORD_VERSION    = -10, /* record written in a newer format version;
                                        left untouched */
    N42_VERIFY_DECODE_ERROR   =  1,  /* packet decode failed (verify_and_send) */
    N42_VERIFY_EXEC_ERROR     =  2,  /* block verification failed (verify_and_send) */
    N42_VERIFY_SEND_ERROR     =  3,  /* receipt serialization failed (verify_and_send) */
    N42_VERIFY_RECORD_REFUSED =  4,  /* verified, but the signed-height record refuses
                                        to sign this (height, hash); nothing signed */
    N42_VERIFY_RECORD_IO      =  5,  /* verified, but the record write failed;
                                        nothing signed */
    N42_VERIFY_FLOOR_REQUIRED =  6,  /* verified, but the record was found corrupt and
                                        n42_set_signed_floor has not been called;
                                        nothing signed */
};

/**
 * Opaque verifier context. Created by n42_verifier_init, freed by n42_verifier_free.
 */
typedef struct VerifierContext VerifierContext;

/**
 * Initialize a new verifier context with a fresh random key.
 *
 * Creates a BLS12-381 keypair, code cache, and async runtime. The key lives
 * only in this context, so its signed-height record is kept in memory and
 * starts empty (the key has never signed before). Use
 * n42_verifier_init_with_key for a key that survives restarts.
 *
 * @param chain_id  The chain ID (e.g., 4242 for N42 devnet).
 * @return  Pointer to the context, or NULL on failure.
 */
VerifierContext* n42_verifier_init(uint64_t chain_id);

/**
 * Generate a random BLS12-381 secret key (32-byte big-endian scalar) for the
 * app to keep in secure storage (Android Keystore-wrapped / iOS Keychain).
 *
 * @param out_buf  Buffer for 32 bytes.
 * @return  N42_OK, or N42_ERR_INVALID_INPUT (-1).
 */
int n42_generate_secret_key(uint8_t* out_buf);

/**
 * Initialize a verifier context with a persistent key and a durable
 * signed-height record (Light client proof v1, section 5 rule 3).
 *
 * Signing rule. Before any receipt signature is released, the record of
 * (key, chain_id, genesis_hash) is consulted and, for a new height, written
 * durably (temp file, fsync, rename, fsync of the directory). The phone
 * signs block (height h, hash) only if
 *   - h > signed_floor, and
 *   - h is above every height it has signed, or the identical message (same
 *     hash, same number, same receipts root) was signed at h before (an
 *     idempotent re-send).
 * A different hash or a different message at a signed height, a height
 * <= signed_floor, and an unsigned height below the last signed one are
 * refused with N42_VERIFY_RECORD_REFUSED. The last 1024 heights are kept; older ones are
 * pruned by raising signed_floor.
 *
 * Record file. `<record_dir>/signed-height-<hex(record_id)>.rec`, with
 *   record_id = sha256("N42/phone-signed-height-record/v1" || pubkey(48)
 *                      || chain_id (u64 big-endian) || genesis_hash(32)).
 * A second key, chain or genesis has its own record: it cannot share or
 * reset this one. Use an app-private directory that is excluded from
 * backup/restore, always the same directory for a key, and one context per
 * key at a time. A second open of the same record fails: in one process
 * whatever directory is named, and across processes on the same directory
 * (an exclusive lock on `<record>.lock` is held while the context lives).
 * Two processes that use two different directories for one key are NOT
 * detected.
 *
 * Restored key. If the record is missing while the key is present, the key
 * is treated as restored: the record never starts empty. Nothing is signed
 * until signed_floor is set, once: by n42_set_signed_floor, or else to the
 * height of the first verified block, which is refused. Only heights above
 * the floor are signed afterwards.
 *
 * Corrupt record. If the record is present but does not decode (it is moved
 * aside as *.corrupt-<unix_ms>), the key certainly signed before. The first
 * verified block does NOT set the floor: n42_verify_and_send returns
 * N42_VERIFY_FLOOR_REQUIRED (6) until the app calls n42_set_signed_floor.
 * The floor is then max(the value passed, the highest height still readable
 * in the damaged file). This state survives a restart for as long as the
 * *.corrupt-* file is there and no floor has been set.
 *
 * Do not delete a *.corrupt-* file before a floor is set: without it and
 * without a record the state is "record missing" again and the first
 * verified block sets the floor. Deleting it is an explicit decision to fall
 * back to that rule.
 *
 * Read salvaged_min_floor (n42_signed_record_info) before calling
 * n42_set_signed_floor. It is read from the damaged file without a checksum;
 * a damaged height can be far too large, and the floor is never set below
 * it. If the value is implausible, do NOT call n42_set_signed_floor: the
 * call would still return N42_OK, the floor could not be set again, and the
 * key would sign nothing more. The remedy comes before the call: a new key,
 * or removing the corrupt copies as the deliberate act above. Removing them
 * takes effect at the next open, and every *.corrupt-* copy counts (the
 * salvaged height is the highest over all of them). After the call the
 * record exists with that floor and removing the copies changes nothing.
 *
 * Newer format. A record with an unknown format version fails the open
 * (N42_ERR_RECORD_VERSION) and is left untouched.
 *
 * Unreadable record. If the record file is present but cannot be read (for
 * example a device still locked after a reboot), the open FAILS and the file
 * is left untouched. This is not the restored-key case: retry the init later.
 *
 * @param chain_id      The chain ID.
 * @param genesis_hash  32-byte genesis block hash G.
 * @param secret_key    32-byte BLS secret key (n42_generate_secret_key).
 * @param record_dir    Null-terminated UTF-8 directory path (created if absent).
 * @return  Pointer to the context, or NULL on an invalid argument or key, an
 *          uncreatable directory, an unreadable record, or a record that is
 *          already open. Use n42_verifier_init_with_key_ex to learn which.
 */
VerifierContext* n42_verifier_init_with_key(uint64_t chain_id,
                                            const uint8_t* genesis_hash,
                                            const uint8_t* secret_key,
                                            const char* record_dir);

/**
 * Same as n42_verifier_init_with_key, with an error code.
 *
 * @param out_err  NULL, or receives N42_OK on success and otherwise:
 *                 N42_ERR_INVALID_INPUT (-1) null/empty/non-UTF-8 argument,
 *                 N42_ERR_INVALID_KEY (-8) invalid secret key,
 *                 N42_ERR_RECORD_STATE (-6) record already open,
 *                 N42_ERR_RECORD_IO (-7) directory not creatable or lockable,
 *                   or record present but unreadable (retry later),
 *                 N42_ERR_RECORD_VERSION (-10) record in a newer format,
 *                 N42_ERR_INTERNAL (-9).
 * @return  Pointer to the context, or NULL on failure.
 */
VerifierContext* n42_verifier_init_with_key_ex(uint64_t chain_id,
                                               const uint8_t* genesis_hash,
                                               const uint8_t* secret_key,
                                               const char* record_dir,
                                               int* out_err);

/**
 * Set signed_floor of a restored key, once, durably; afterwards only heights
 * above it are signed.
 *
 * The floor must be at least the highest height this key has ever seen or
 * signed a receipt for, NOT the highest final height: the phone signs before
 * finality, so it may have signed heights above the last final one, and a
 * floor below them would allow a second hash there. If the app cannot know
 * that height, pass the current chain tip or higher. (Until the phone
 * verifies finality itself, phone steps 3 and 4, the library cannot check
 * this value.)
 *
 * After a corrupt record the floor becomes max(floor, salvaged_min_floor);
 * read salvaged_min_floor first (see "Corrupt record" above): if it is
 * implausibly high, this call disables the key for good.
 *
 * @return  N42_OK, or N42_ERR_INVALID_INPUT (-1) if ctx is NULL,
 *          N42_ERR_RECORD_STATE (-6) if the floor is already set (or the
 *          context has an ephemeral key), N42_ERR_RECORD_IO (-7).
 */
int n42_set_signed_floor(VerifierContext* ctx, uint64_t floor);

/**
 * Get the signed-height record summary as a JSON string.
 *
 * JSON fields: record_id, persistent, format_version, load ("ephemeral" |
 * "loaded" | "missing" | "corrupt"), floor_required (true after a corrupt
 * record until n42_set_signed_floor), salvaged_min_floor (null if none),
 * chain_id, genesis, signed_floor
 * (null if none), floor_pending, last_signed_height (null if none), entries.
 *
 * @return  Bytes written (excluding null), or N42_ERR_INVALID_INPUT (-1),
 *          N42_ERR_BUFFER_TOO_SMALL (-3).
 */
int n42_signed_record_info(VerifierContext* ctx, char* out_buf, size_t buf_len);

/**
 * Connect to a StarHub QUIC server.
 *
 * Performs the BLS public key handshake after connecting.
 *
 * @param ctx            Valid context from n42_verifier_init.
 * @param host           Null-terminated hostname or IP address.
 * @param port           Port number (default: 9443).
 * @param cert_hash      SHA-256 hash of expected server certificate (32 bytes),
 *                       or NULL for dev mode (accept any certificate).
 * @param cert_hash_len  Must be 0 (dev mode) or 32 (pinned).
 * @return  N42_OK on success, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or host is NULL,
 *          N42_ERR_INVALID_CERT_HASH (-4) if cert_hash_len is not 0 or 32,
 *          N42_ERR_CONNECT_FAILED (-5) if QUIC connection fails.
 */
int n42_connect(VerifierContext* ctx, const char* host, uint16_t port,
                const uint8_t* cert_hash, size_t cert_hash_len);

/**
 * Poll for the next pending verification packet (non-blocking).
 *
 * @param ctx      Valid context.
 * @param out_buf  Buffer to receive packet data.
 * @param buf_len  Size of the output buffer.
 * @return  Number of bytes written (>0), 0 if no data, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or out_buf is NULL,
 *          N42_ERR_NOT_CONNECTED (-2) if not connected,
 *          N42_ERR_BUFFER_TOO_SMALL (-3) if buffer is too small.
 */
int n42_poll_packet(VerifierContext* ctx, uint8_t* out_buf, size_t buf_len);

/**
 * Verify a packet (EVM execution + BLS signature) and send the receipt.
 *
 * This is the main verification entry point. It:
 * 1. Decodes the verification packet
 * 2. Re-executes all transactions using the EVM
 * 3. Verifies the receipts root matches
 * 4. Consults the signed-height record and makes a new height durable
 *    (see n42_verifier_init_with_key); refuses otherwise
 * 5. Signs the result with BLS12-381
 * 6. Sends the signed receipt back via QUIC
 *
 * @param ctx   Valid context.
 * @param data  Packet data from n42_poll_packet.
 * @param len   Length of packet data.
 * @return  N42_OK (0) on success, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or data is NULL or len is 0,
 *          N42_VERIFY_DECODE_ERROR (1) if packet decode fails,
 *          N42_VERIFY_EXEC_ERROR (2) if block verification fails,
 *          N42_VERIFY_SEND_ERROR (3) if receipt serialization fails,
 *          N42_VERIFY_RECORD_REFUSED (4) if the signed-height record refuses,
 *          N42_VERIFY_RECORD_IO (5) if the record write fails,
 *          N42_VERIFY_FLOOR_REQUIRED (6) if a corrupt record still needs
 *          n42_set_signed_floor.
 *          On 4 and 5 no signature was produced or sent.
 */
int n42_verify_and_send(VerifierContext* ctx, const uint8_t* data, size_t len);

/**
 * Verify an SBMT state proof (a single account/storage entry) against a block's
 * combined SBMT state root, using pure blake3. Stateless — no context required,
 * no block re-execution, no network.
 *
 * @param proof_data  bincode(ShardedBmtProof) — the hex-decoded `proofHex` from
 *                    the n42_jmtProof RPC response.
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined SBMT root (from n42_jmtRoot).
 * @return  N42_OK (0) if valid, or:
 *          N42_ERR_INVALID_INPUT (-1) if proof_data/state_root is NULL or len is 0,
 *          N42_VERIFY_DECODE_ERROR (1) if the proof fails to decode,
 *          N42_VERIFY_EXEC_ERROR (2) if verification fails.
 */
int n42_verify_state_proof(const uint8_t* proof_data, size_t proof_len, const uint8_t* state_root);

/**
 * Verify an SBMT account proof and bind it to the queried account address.
 *
 * @param proof_data  bincode(ShardedBmtProof).
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined SBMT root.
 * @param address     Pointer to the 20-byte account address.
 * @return  N42_OK (0) if valid, or -1/1/2 as documented for n42_verify_state_proof.
 */
int n42_verify_account_proof(
    const uint8_t* proof_data,
    size_t proof_len,
    const uint8_t* state_root,
    const uint8_t* address
);

/**
 * Verify an SBMT storage proof and bind it to the queried account + slot.
 *
 * @param proof_data  bincode(ShardedBmtProof).
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined SBMT root.
 * @param address     Pointer to the 20-byte account address.
 * @param slot        Pointer to the 32-byte big-endian storage slot.
 * @return  N42_OK (0) if valid, or -1/1/2 as documented for n42_verify_state_proof.
 */
int n42_verify_storage_proof(
    const uint8_t* proof_data,
    size_t proof_len,
    const uint8_t* state_root,
    const uint8_t* address,
    const uint8_t* slot
);

/**
 * Verify a twig state proof against a block's combined twig state root.
 *
 * @param proof_data  bincode(ShardedTwigProof) from n42_twigProof.
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined twig root from n42_twigRoot.
 * @return  N42_OK (0) if valid, or -1/1/2 as documented for n42_verify_state_proof.
 */
int n42_verify_twig_state_proof(
    const uint8_t* proof_data,
    size_t proof_len,
    const uint8_t* state_root
);

/**
 * Verify a twig account proof and bind it to the queried account address.
 *
 * @param proof_data  bincode(ShardedTwigProof).
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined twig root.
 * @param address     Pointer to the 20-byte account address.
 * @return  N42_OK (0) if valid, or -1/1/2 as documented for n42_verify_state_proof.
 */
int n42_verify_twig_account_proof(
    const uint8_t* proof_data,
    size_t proof_len,
    const uint8_t* state_root,
    const uint8_t* address
);

/**
 * Verify a twig storage proof and bind it to the queried account + slot.
 *
 * @param proof_data  bincode(ShardedTwigProof).
 * @param proof_len   Length of proof_data.
 * @param state_root  Pointer to the 32-byte combined twig root.
 * @param address     Pointer to the 20-byte account address.
 * @param slot        Pointer to the 32-byte big-endian storage slot.
 * @return  N42_OK (0) if valid, or -1/1/2 as documented for n42_verify_state_proof.
 */
int n42_verify_twig_storage_proof(
    const uint8_t* proof_data,
    size_t proof_len,
    const uint8_t* state_root,
    const uint8_t* address,
    const uint8_t* slot
);

/**
 * Get information about the last verification as a JSON string.
 *
 * JSON fields: block_number, block_hash, computed_receipts_root,
 * tx_count, witness_accounts, uncached_bytecodes,
 * packet_size_bytes, verify_time_ms, signature.
 *
 * @param ctx      Valid context.
 * @param out_buf  Buffer for the null-terminated JSON string.
 * @param buf_len  Size of the output buffer.
 * @return  Number of bytes written (excluding null), 0 if no info, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or out_buf is NULL,
 *          N42_ERR_BUFFER_TOO_SMALL (-3) if buffer is too small.
 */
int n42_last_verify_info(VerifierContext* ctx, char* out_buf, size_t buf_len);

/**
 * Get the BLS12-381 public key (48 bytes).
 *
 * @param ctx      Valid context.
 * @param out_buf  Buffer for the 48-byte public key.
 * @return  N42_OK on success, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or out_buf is NULL.
 */
int n42_get_pubkey(VerifierContext* ctx, uint8_t* out_buf);

/**
 * Get verifier statistics as a JSON string.
 *
 * JSON fields: blocks_verified, success_count, failure_count,
 * avg_time_ms, success_rate, dropped_packets.
 *
 * @param ctx      Valid context.
 * @param out_buf  Buffer for the null-terminated JSON string.
 * @param buf_len  Size of the output buffer.
 * @return  Number of bytes written (excluding null), or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx or out_buf is NULL,
 *          N42_ERR_BUFFER_TOO_SMALL (-3) if buffer is too small.
 */
int n42_get_stats(VerifierContext* ctx, char* out_buf, size_t buf_len);

/**
 * Disconnect from the StarHub server.
 *
 * @param ctx  Valid context.
 * @return  N42_OK on success, or:
 *          N42_ERR_INVALID_INPUT (-1) if ctx is NULL,
 *          N42_ERR_NOT_CONNECTED (-2) if not connected.
 */
int n42_disconnect(VerifierContext* ctx);

/**
 * Free the verifier context and all associated resources.
 *
 * Safe to call with NULL (no-op). Must not be called more than once
 * for the same pointer.
 *
 * @param ctx  Context to free, or NULL.
 */
void n42_verifier_free(VerifierContext* ctx);

#ifdef __cplusplus
}
#endif

#endif /* N42_MOBILE_H */
