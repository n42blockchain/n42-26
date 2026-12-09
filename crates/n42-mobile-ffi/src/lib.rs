use alloy_primitives::B256;
use n42_mobile::code_cache::CodeCache;
use n42_mobile::packet::{decode_packet, decode_stream_packet};
use n42_mobile::receipt::{VerificationReceipt, build_signing_message, sign_receipt};
use n42_mobile::verifier::{
    update_cache_after_stream_verify, update_cache_after_verify, verify_block, verify_block_stream,
};
use n42_primitives::BlsSecretKey;
use sha2::{Digest, Sha256};
use std::ffi::{CStr, c_char, c_int};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{error, info, warn};

mod context;
mod file_lock;
mod signed_record;
mod transport;

use signed_record::{Authorization, RecordError, RecordKey, SignedHeightRecord};

use context::{
    DEFAULT_CODE_CACHE_CAPACITY, LastVerifyInfo, QuicConnection, VerifyStats, lock_or_recover,
    safe_cint,
};
#[cfg(test)]
use transport::apply_cache_sync;
use transport::{connect_quic, is_v2_wire_format, recv_loop};

pub use context::VerifierContext;

use alloy_primitives::{Address, U256};
use n42_mobile::state_proof::{
    ShardedBmtProof, ShardedTwigProof, verify_account_proof, verify_state_proof,
    verify_storage_proof, verify_twig_account_proof, verify_twig_state_proof,
    verify_twig_storage_proof,
};

// ── Android JNI bridge ──
#[cfg(target_os = "android")]
mod android;

// ── iOS integration documentation and C header ──
// ios.rs contains Swift integration docs, build instructions, and the C header constant.
// It has no platform-specific runtime code, so we compile it everywhere for IDE support.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
mod ios;

/// FFI error type for structured error reporting.
///
/// Each variant maps to a distinct C error code, enabling callers to
/// differentiate error causes without parsing log messages.
#[derive(Debug, thiserror::Error)]
enum FfiError {
    #[error("null context pointer")]
    NullContext,
    #[error("null buffer pointer")]
    NullBuffer,
    #[error("null host string")]
    NullHost,
    #[error("not connected to StarHub")]
    NotConnected,
    #[error("output buffer too small (need {need}, have {have})")]
    BufferTooSmall { need: usize, have: usize },
    #[error("invalid cert_hash length: expected 0 or 32, got {0}")]
    InvalidCertHashLen(usize),
    #[error("QUIC connection failed: {0}")]
    ConnectFailed(Box<dyn std::error::Error + Send + Sync>),
    #[error("packet decode failed: {0}")]
    PacketDecode(String),
    #[error("block verification failed: {0}")]
    VerifyFailed(String),
    #[error("receipt serialization failed: {0}")]
    SerializeFailed(String),
    #[error("null or zero-length data")]
    InvalidData,
    #[error("signing refused by the signed-height record: {0}")]
    RecordRefused(String),
    #[error("signed-height record write failed; nothing signed: {0}")]
    RecordIo(String),
    #[error("signed-height record state: {0}")]
    RecordState(String),
    #[error("signed-height record I/O: {0}")]
    RecordSetupIo(String),
    #[error("signed-height record needs an explicit floor; nothing signed: {0}")]
    RecordFloorRequired(String),
    #[error("signed-height record format: {0}")]
    RecordVersion(String),
    #[error("invalid BLS secret key: {0}")]
    InvalidKey(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl FfiError {
    /// Maps a record error raised while authorizing a receipt.
    fn from_record_authorize(e: RecordError) -> Self {
        if matches!(e, RecordError::FloorRequired { .. }) {
            Self::RecordFloorRequired(e.to_string())
        } else if e.is_refusal() {
            Self::RecordRefused(e.to_string())
        } else {
            Self::RecordIo(e.to_string())
        }
    }

    /// Maps a record error raised by a record management call.
    fn from_record_manage(e: RecordError) -> Self {
        match e {
            RecordError::Io(_) | RecordError::Unreadable { .. } => {
                Self::RecordSetupIo(e.to_string())
            }
            RecordError::UnsupportedVersion { .. } => Self::RecordVersion(e.to_string()),
            other => Self::RecordState(other.to_string()),
        }
    }
}

impl FfiError {
    /// Maps to a C error code and logs the error.
    fn into_code(self) -> c_int {
        let code = match &self {
            Self::NullContext | Self::NullBuffer | Self::NullHost | Self::InvalidData => -1,
            Self::NotConnected => -2,
            Self::BufferTooSmall { .. } => -3,
            Self::InvalidCertHashLen(_) => -4,
            Self::ConnectFailed(_) => -5,
            Self::PacketDecode(_) => 1,
            Self::VerifyFailed(_) => 2,
            Self::SerializeFailed(_) => 3,
            Self::RecordRefused(_) => 4,
            Self::RecordIo(_) => 5,
            Self::RecordFloorRequired(_) => 6,
            Self::RecordVersion(_) => -10,
            Self::RecordState(_) => -6,
            Self::RecordSetupIo(_) => -7,
            Self::InvalidKey(_) => -8,
            Self::Internal(_) => -9,
        };
        let msg = format!("FFI error (code={}): {}", code, self);
        warn!(code, error = %self, "FFI error");
        #[cfg(target_os = "android")]
        {
            if let Ok(tag) = std::ffi::CString::new("N42-FFI") {
                if let Ok(cmsg) = std::ffi::CString::new(msg.as_str()) {
                    unsafe {
                        unsafe extern "C" {
                            fn __android_log_write(
                                prio: i32,
                                tag: *const c_char,
                                text: *const c_char,
                            ) -> i32;
                        }
                        __android_log_write(
                            6,
                            tag.as_ptr() as *const c_char,
                            cmsg.as_ptr() as *const c_char,
                        ); // 6 = ERROR
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = msg;
        }
        code
    }
}

// ── C FFI API ──

fn init_tracing() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "n42_mobile_ffi=info".parse().expect("static filter")),
            )
            .try_init();
    });
}

/// Builds a context around a signing key and its signed-height record.
fn new_context(
    chain_id: u64,
    signing_key: BlsSecretKey,
    record: SignedHeightRecord,
) -> Option<Box<VerifierContext>> {
    let pubkey_bytes = signing_key.public_key().to_bytes();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("n42-ffi")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!("failed to create tokio runtime: {}", e);
            return None;
        }
    };
    Some(Box::new(VerifierContext {
        chain_id,
        record: Mutex::new(record),
        chain_spec: n42_chainspec::n42_dev_chainspec(),
        signing_key,
        pubkey_bytes,
        code_cache: Arc::new(Mutex::new(CodeCache::new(DEFAULT_CODE_CACHE_CAPACITY))),
        runtime,
        connection: Mutex::new(None),
        stats: Mutex::new(VerifyStats::default()),
        last_info: Mutex::new(None),
    }))
}

/// Initializes a new verifier context with a fresh random key.
///
/// Creates a BLS12-381 keypair, a `CodeCache`, and a tokio runtime.
/// The key exists only in this context, so its signed-height record is kept
/// in memory (it starts empty: the key has never signed before and cannot
/// outlive the process). For a key that persists across restarts use
/// `n42_verifier_init_with_key`.
/// Returns a pointer to the context, or null on failure.
///
/// # Safety
/// The returned pointer must be freed with `n42_verifier_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verifier_init(chain_id: u64) -> *mut VerifierContext {
    init_tracing();

    let signing_key = match BlsSecretKey::random() {
        Ok(key) => key,
        Err(e) => {
            error!("failed to generate BLS key: {}", e);
            return std::ptr::null_mut();
        }
    };
    let record = SignedHeightRecord::ephemeral(RecordKey {
        pubkey: signing_key.public_key().to_bytes(),
        chain_id,
        genesis: n42_chainspec::n42_dev_chainspec().genesis_hash(),
    });
    match new_context(chain_id, signing_key, record) {
        Some(ctx) => {
            info!(chain_id, "verifier context initialized (ephemeral key)");
            Box::into_raw(ctx)
        }
        None => std::ptr::null_mut(),
    }
}

/// Generates a random BLS12-381 secret key (32 bytes, big-endian scalar) for
/// the app to store in its secure storage and pass to
/// `n42_verifier_init_with_key`.
///
/// # Safety
/// `out_buf` must point to at least 32 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_generate_secret_key(out_buf: *mut u8) -> c_int {
    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }
    match BlsSecretKey::random() {
        Ok(key) => {
            let bytes = key.to_bytes();
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, 32) };
            0
        }
        Err(e) => {
            error!("failed to generate BLS key: {}", e);
            FfiError::InvalidData.into_code()
        }
    }
}

/// Initializes a verifier context with a persistent key and a durable
/// signed-height record (Light client proof v1, §5 rule 3).
///
/// The record is the file `signed-height-<record_id>.rec` in `record_dir`,
/// where `record_id = sha256("N42/phone-signed-height-record/v1" ‖ pubkey 48 ‖
/// chain_id u64 BE ‖ genesis_hash 32)`: a second key, chain or genesis uses a
/// different record and can neither share nor reset this one.
///
/// If the record is missing, the key is treated as restored: nothing is
/// signed until `signed_floor` is set once, either by `n42_set_signed_floor`
/// or, failing that, to the height of the first verified block (that block
/// is not signed).
///
/// If the record is corrupt, the key certainly signed before: nothing is
/// signed until the app calls `n42_set_signed_floor` (`n42_verify_and_send`
/// returns 6 until then; the first block does not set the floor). The floor
/// is never set below the highest height still readable in the damaged file.
///
/// A record written in a newer format version fails the open (-10) and is
/// left untouched.
///
/// If the record file is present but cannot be read (for example on a device
/// that is still locked after a reboot), the open fails and the file is left
/// untouched: retry later. It is never treated as a lost record.
///
/// Returns null on a null/invalid argument, an invalid secret key, an
/// uncreatable `record_dir`, an unreadable record, or when this record is
/// already open (in this process through any directory, or in another process
/// on the same directory). `n42_verifier_init_with_key_ex` also reports why.
///
/// # Safety
/// `genesis_hash` and `secret_key` must point to 32 readable bytes each.
/// `record_dir` must be a valid null-terminated UTF-8 path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verifier_init_with_key(
    chain_id: u64,
    genesis_hash: *const u8,
    secret_key: *const u8,
    record_dir: *const c_char,
) -> *mut VerifierContext {
    unsafe {
        n42_verifier_init_with_key_ex(
            chain_id,
            genesis_hash,
            secret_key,
            record_dir,
            std::ptr::null_mut(),
        )
    }
}

/// `n42_verifier_init_with_key` with an error code: when `out_err` is not
/// null it receives 0 on success, or on failure (null return) one of
/// -1 (null or invalid argument), -8 (`N42_ERR_INVALID_KEY`),
/// -6 (`N42_ERR_RECORD_STATE`: the record is already open),
/// -7 (`N42_ERR_RECORD_IO`: the directory cannot be created or locked, or the
/// record is present but unreadable; nothing was changed, retry later),
/// -10 (`N42_ERR_RECORD_VERSION`: the record has a newer format version),
/// -9 (`N42_ERR_INTERNAL`).
///
/// # Safety
/// As `n42_verifier_init_with_key`; `out_err` must be null or point to a
/// writable `int`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verifier_init_with_key_ex(
    chain_id: u64,
    genesis_hash: *const u8,
    secret_key: *const u8,
    record_dir: *const c_char,
    out_err: *mut c_int,
) -> *mut VerifierContext {
    init_tracing();

    let (ptr, code) = match unsafe { init_with_key(chain_id, genesis_hash, secret_key, record_dir) }
    {
        Ok(ctx) => (Box::into_raw(ctx), 0),
        Err(e) => (std::ptr::null_mut(), e.into_code()),
    };
    if !out_err.is_null() {
        unsafe { *out_err = code };
    }
    ptr
}

/// # Safety
/// As `n42_verifier_init_with_key`.
unsafe fn init_with_key(
    chain_id: u64,
    genesis_hash: *const u8,
    secret_key: *const u8,
    record_dir: *const c_char,
) -> Result<Box<VerifierContext>, FfiError> {
    if genesis_hash.is_null() || secret_key.is_null() || record_dir.is_null() {
        return Err(FfiError::InvalidData);
    }
    let mut sk = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(secret_key, sk.as_mut_ptr(), 32) };
    let signing_key = BlsSecretKey::from_bytes(&sk);
    sk.fill(0);
    let signing_key = signing_key.map_err(|e| FfiError::InvalidKey(e.to_string()))?;
    let genesis = B256::from_slice(unsafe { std::slice::from_raw_parts(genesis_hash, 32) });
    let dir = match unsafe { CStr::from_ptr(record_dir) }.to_str() {
        Ok(s) if !s.is_empty() => std::path::PathBuf::from(s),
        // Empty or not UTF-8.
        _ => return Err(FfiError::InvalidData),
    };
    let key = RecordKey {
        pubkey: signing_key.public_key().to_bytes(),
        chain_id,
        genesis,
    };
    let record = SignedHeightRecord::open(&dir, key).map_err(FfiError::from_record_manage)?;
    let ctx = new_context(chain_id, signing_key, record)
        .ok_or_else(|| FfiError::Internal("tokio runtime".into()))?;
    info!(chain_id, record_id = %key.record_id(), "verifier context initialized (persistent key)");
    Ok(ctx)
}

/// Sets `signed_floor` of a restored key (missing or corrupt record), once,
/// durably: afterwards only heights above `floor` are signed.
///
/// Pass a height that is at least the highest height this key has ever seen
/// or signed a receipt for, NOT the highest final height: the phone signs
/// before finality, so it may have signed heights above the last final one,
/// and a floor below them would allow a second hash there. If the app cannot
/// know that height, pass the current chain tip (or higher).
///
/// After a corrupt record this call is required before anything is signed,
/// and the floor becomes `max(floor, salvaged_min_floor)` (see
/// `n42_signed_record_info`).
///
/// Returns 0, -1 (null ctx), -6 (`N42_ERR_RECORD_STATE`: the floor is already
/// set or the record is not a restored one), or -7 (`N42_ERR_RECORD_IO`).
///
/// # Safety
/// `ctx` must be a valid pointer from `n42_verifier_init*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_set_signed_floor(ctx: *mut VerifierContext, floor: u64) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };
    match lock_or_recover(&ctx.record).set_restore_floor(floor) {
        Ok(()) => 0,
        Err(e) => FfiError::from_record_manage(e).into_code(),
    }
}

/// Writes the signed-height record summary as a null-terminated JSON string.
///
/// Fields: record_id, persistent, format_version, load (ephemeral|loaded|missing|corrupt),
/// chain_id, genesis, signed_floor (null if none), floor_pending, floor_required
/// (corrupt record: `n42_set_signed_floor` must be called), salvaged_min_floor,
/// last_signed_height (null if none), entries.
/// Returns bytes written (excluding the null), -1, or -3 (buffer too small).
///
/// # Safety
/// `ctx` must be valid. `out_buf` must have at least `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_signed_record_info(
    ctx: *mut VerifierContext,
    out_buf: *mut c_char,
    buf_len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };
    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }
    let json = lock_or_recover(&ctx.record).info_json().to_string();
    let bytes = json.as_bytes();
    if bytes.len() + 1 > buf_len {
        return FfiError::BufferTooSmall {
            need: bytes.len() + 1,
            have: buf_len,
        }
        .into_code();
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf as *mut u8, bytes.len());
        *out_buf.add(bytes.len()) = 0;
    }
    safe_cint(bytes.len())
}

/// Consults the signed-height record and, only once `(block_number,
/// block_hash, digest of the message to sign)` is durably recorded, signs the
/// receipt. A recorded height is re-signed only for the identical message.
fn authorize_and_sign(
    ctx: &VerifierContext,
    block_hash: B256,
    block_number: u64,
    computed_receipts_root: B256,
    timestamp_ms: u64,
) -> Result<VerificationReceipt, FfiError> {
    // The digest of exactly what `sign_receipt` signs below.
    let message = build_signing_message(&block_hash, block_number, &computed_receipts_root);
    let message_digest = B256::from_slice(&Sha256::digest(&message));
    match lock_or_recover(&ctx.record).authorize(block_number, block_hash, message_digest) {
        Ok(Authorization::Recorded) => {}
        Ok(Authorization::AlreadyRecorded) => {
            info!(block_number, %block_hash, "re-signing a recorded message");
        }
        Err(e) => return Err(FfiError::from_record_authorize(e)),
    }
    Ok(sign_receipt(
        block_hash,
        block_number,
        computed_receipts_root,
        timestamp_ms,
        &ctx.signing_key,
    ))
}

/// Returns the block number of a V1 packet, taken from its header.
///
/// `verify_block` binds the header to `block_hash` only, so the packet's own
/// `block_number` field is not authenticated by it. The number that goes into
/// the signed-height record and into the signature must be the header's, and
/// a packet whose label differs from its header is refused.
fn v1_block_number(packet_number: u64, header_rlp: &[u8]) -> Result<u64, FfiError> {
    use alloy_rlp::Decodable;
    let header = alloy_consensus::Header::decode(&mut &header_rlp[..])
        .map_err(|e| FfiError::VerifyFailed(format!("header decode: {e}")))?;
    if header.number != packet_number {
        return Err(FfiError::VerifyFailed(format!(
            "packet block_number {packet_number} does not match header number {}",
            header.number
        )));
    }
    Ok(header.number)
}

/// Connects to a StarHub QUIC server.
///
/// Sends the BLS public key as the handshake message.
/// Returns 0 on success, negative on error.
///
/// # Safety
/// `ctx` must be a valid pointer from `n42_verifier_init`.
/// `host` must be a valid null-terminated C string.
/// `cert_hash` is NULL (dev mode, accept any cert) or 32 bytes (SHA-256 of server cert).
/// `cert_hash_len` must be 0 or 32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_connect(
    ctx: *mut VerifierContext,
    host: *const c_char,
    port: u16,
    cert_hash: *const u8,
    cert_hash_len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if host.is_null() {
        return FfiError::NullHost.into_code();
    }
    let host_str = match unsafe { CStr::from_ptr(host) }.to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return FfiError::NullHost.into_code(),
    };

    let expected_cert_hash = if cert_hash.is_null() || cert_hash_len == 0 {
        None
    } else if cert_hash_len == 32 {
        let mut hash = [0u8; 32];
        unsafe { std::ptr::copy_nonoverlapping(cert_hash, hash.as_mut_ptr(), 32) };
        Some(hash)
    } else {
        return FfiError::InvalidCertHashLen(cert_hash_len).into_code();
    };

    let pubkey_bytes = ctx.pubkey_bytes;
    // Log connection attempt details for debugging
    info!(host = %host_str, port, cert_pinned = expected_cert_hash.is_some(), "attempting QUIC connection");
    let connect_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ctx.runtime.block_on(connect_quic(
            &host_str,
            port,
            &pubkey_bytes,
            expected_cert_hash,
        ))
    }));
    let connect_result = match connect_result {
        Ok(r) => r,
        Err(panic_err) => {
            let msg = format!("panic in connect_quic: {:?}", panic_err);
            error!("{}", msg);
            return FfiError::ConnectFailed(msg.into()).into_code();
        }
    };
    match connect_result {
        Ok((connection, pending_packets)) => {
            let conn_clone = connection.clone();
            let packets_clone = pending_packets.clone();
            let cache_clone = ctx.code_cache.clone();
            let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let dropped_clone = dropped.clone();
            let recv_task = ctx.runtime.spawn(async move {
                recv_loop(conn_clone, packets_clone, cache_clone, dropped_clone).await;
            });
            *lock_or_recover(&ctx.connection) = Some(QuicConnection {
                connection,
                pending_packets,
                dropped_count: dropped,
                _recv_task: recv_task,
            });
            info!(%host_str, port, "connected to StarHub");
            0
        }
        Err(e) => FfiError::ConnectFailed(e).into_code(),
    }
}

/// Polls for the next pending verification packet (non-blocking).
///
/// Copies packet data to `out_buf`. Returns bytes written, 0 if no packet, or -1 on error.
///
/// # Safety
/// `ctx` must be valid. `out_buf` must have at least `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_poll_packet(
    ctx: *mut VerifierContext,
    out_buf: *mut u8,
    buf_len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }

    let conn_guard = lock_or_recover(&ctx.connection);
    let conn = match conn_guard.as_ref() {
        Some(c) => c,
        None => return FfiError::NotConnected.into_code(),
    };

    let mut queue = lock_or_recover(&conn.pending_packets);
    match queue.pop_front() {
        Some(data) => {
            if data.len() > buf_len {
                let need = data.len();
                queue.push_front(data);
                return FfiError::BufferTooSmall {
                    need,
                    have: buf_len,
                }
                .into_code();
            }
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), out_buf, data.len()) }
            safe_cint(data.len())
        }
        None => 0,
    }
}

/// Verifies a packet (EVM re-execution + BLS signature) and sends the receipt.
///
/// Auto-detects V2 wire format (magic `N2`) vs V1 (legacy bincode).
/// Returns 0 on success, non-zero on error.
///
/// # Safety
/// `ctx` must be valid. `data` must point to `len` valid bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_and_send(
    ctx: *mut VerifierContext,
    data: *const u8,
    len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if data.is_null() || len == 0 {
        return FfiError::InvalidData.into_code();
    }

    let packet_bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let start = Instant::now();

    // Decode the packet and run EVM verification.
    let (block_hash, block_number, tx_count, witness_count, uncached_count, result) =
        if is_v2_wire_format(packet_bytes) {
            let packet = match decode_stream_packet(packet_bytes) {
                Ok(p) => p,
                Err(e) => return FfiError::PacketDecode(format!("V2: {e}")).into_code(),
            };
            let block_hash = packet.block_hash;
            let (block_number, _header_rr) = packet.header_info().unwrap_or((0, B256::ZERO));
            let tx_count = packet.transactions.len();
            let uncached_count = packet.bytecodes.len();

            let verify_result = {
                let mut cache = lock_or_recover(&ctx.code_cache);
                verify_block_stream(&packet, &mut cache, ctx.chain_spec.clone())
            };
            let result = match verify_result {
                Ok(r) => r,
                Err(e) => {
                    let mut stats = lock_or_recover(&ctx.stats);
                    stats.blocks_verified += 1;
                    stats.failure_count += 1;
                    return FfiError::VerifyFailed(format!("V2: {e}")).into_code();
                }
            };
            {
                let mut cache = lock_or_recover(&ctx.code_cache);
                update_cache_after_stream_verify(&packet, &mut cache);
            }
            (
                block_hash,
                block_number,
                tx_count,
                0usize,
                uncached_count,
                result,
            )
        } else {
            let packet = match decode_packet(packet_bytes) {
                Ok(p) => p,
                Err(e) => return FfiError::PacketDecode(e.to_string()).into_code(),
            };
            let block_hash = packet.block_hash;
            let block_number = match v1_block_number(packet.block_number, &packet.header_rlp) {
                Ok(n) => n,
                Err(e) => {
                    let mut stats = lock_or_recover(&ctx.stats);
                    stats.blocks_verified += 1;
                    stats.failure_count += 1;
                    return e.into_code();
                }
            };
            let tx_count = packet.transactions.len();
            let witness_count = packet.witness_accounts.len();
            let uncached_count = packet.uncached_bytecodes.len();

            let verify_result = {
                let mut cache = lock_or_recover(&ctx.code_cache);
                verify_block(&packet, &mut cache, ctx.chain_spec.clone())
            };
            let result = match verify_result {
                Ok(r) => r,
                Err(e) => {
                    let mut stats = lock_or_recover(&ctx.stats);
                    stats.blocks_verified += 1;
                    stats.failure_count += 1;
                    return FfiError::VerifyFailed(e.to_string()).into_code();
                }
            };
            {
                let mut cache = lock_or_recover(&ctx.code_cache);
                update_cache_after_verify(&packet, &mut cache);
            }
            (
                block_hash,
                block_number,
                tx_count,
                witness_count,
                uncached_count,
                result,
            )
        };

    let verify_time_ms = start.elapsed().as_millis() as u64;
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    // §5 rule 3: the record is durable before the signature exists.
    let receipt = match authorize_and_sign(
        ctx,
        block_hash,
        block_number,
        result.computed_receipts_root,
        timestamp_ms,
    ) {
        Ok(r) => r,
        Err(e) => {
            let mut stats = lock_or_recover(&ctx.stats);
            stats.blocks_verified += 1;
            stats.failure_count += 1;
            return e.into_code();
        }
    };

    {
        let mut stats = lock_or_recover(&ctx.stats);
        stats.blocks_verified += 1;
        stats.success_count += 1;
        stats.total_verify_time_ms += verify_time_ms;
    }

    let sig_bytes = receipt.signature.to_bytes();
    *lock_or_recover(&ctx.last_info) = Some(LastVerifyInfo {
        block_number,
        block_hash: format!("{:#x}", block_hash),
        computed_receipts_root: format!("{:#x}", result.computed_receipts_root),
        tx_count,
        witness_accounts: witness_count,
        uncached_bytecodes: uncached_count,
        packet_size_bytes: len,
        verify_time_ms,
        signature: hex::encode(sig_bytes),
    });

    info!(block_number, computed_rr = %result.computed_receipts_root, verify_time_ms, "block verified");

    // Send receipt via QUIC.
    let conn_guard = lock_or_recover(&ctx.connection);
    if let Some(conn) = conn_guard.as_ref() {
        let receipt_bytes = match bincode::serialize(&receipt) {
            Ok(b) => b,
            Err(e) => return FfiError::SerializeFailed(e.to_string()).into_code(),
        };
        let connection = conn.connection.clone();
        ctx.runtime.spawn(async move {
            match connection.open_uni().await {
                Ok(mut stream) => {
                    if let Err(e) = stream.write_all(&receipt_bytes).await {
                        warn!("failed to send receipt: {}", e);
                    }
                    let _ = stream.finish();
                }
                Err(e) => warn!("failed to open uni stream for receipt: {}", e),
            }
        });
    }

    0
}

/// Gets information about the last verification as a null-terminated JSON string.
///
/// Returns bytes written (excluding null terminator), 0 if no data, or -1 on error.
///
/// # Safety
/// `ctx` must be valid. `out_buf` must have at least `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_last_verify_info(
    ctx: *mut VerifierContext,
    out_buf: *mut c_char,
    buf_len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }

    let info_guard = lock_or_recover(&ctx.last_info);
    let info = match info_guard.as_ref() {
        Some(i) => i,
        None => return 0,
    };

    let json = match serde_json::to_string(info) {
        Ok(s) => s,
        Err(_) => return FfiError::SerializeFailed("JSON serialization failed".into()).into_code(),
    };

    if json.len() + 1 > buf_len {
        return FfiError::BufferTooSmall {
            need: json.len() + 1,
            have: buf_len,
        }
        .into_code();
    }

    unsafe {
        std::ptr::copy_nonoverlapping(json.as_ptr(), out_buf as *mut u8, json.len());
        *out_buf.add(json.len()) = 0;
    }
    safe_cint(json.len())
}

/// Verifies an SBMT state proof (a single account/storage entry) against a
/// block's combined SBMT state root, using pure blake3 — no block re-execution,
/// no network. Stateless: does not require a `VerifierContext`.
///
/// `proof_data` is `bincode(ShardedBmtProof)` — exactly the bytes returned in the
/// `n42_jmtProof` RPC response's `proofHex` field (hex-decoded). `state_root`
/// points to the 32-byte combined SBMT root from `n42_jmtRoot`.
///
/// Returns:
/// - `0`  proof is valid (inclusion or exclusion);
/// - `1`  proof failed to decode;
/// - `2`  verification failed (wrong root / tampered / value mismatch);
/// - `-1` null or zero-length arguments.
///
/// # Safety
/// `proof_data` must point to `proof_len` valid bytes; `state_root` to 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_state_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
) -> c_int {
    if proof_data.is_null() || proof_len == 0 || state_root.is_null() {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedBmtProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("SBMT proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };

    match verify_state_proof(&proof, B256::from(root)) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("SBMT proof: {e}")).into_code(),
    }
}

/// Like [`n42_verify_state_proof`], but **binds the proof to a queried account**.
///
/// Derives the canonical account key for the 20-byte `address` and rejects the
/// proof unless its leaf key and shard match — closing the gap where an
/// untrusted server answers a query for account A with a valid proof for an
/// unrelated account B (or a wrong-shard non-membership proof for A). Light
/// clients verifying against an untrusted RPC should use this, not the unbound
/// variant.
///
/// Returns: `0` valid; `1` decode failed; `2` verification failed (wrong root /
/// tampered / key or shard mismatch); `-1` null/short arguments.
///
/// # Safety
/// `proof_data` → `proof_len` bytes; `state_root` → 32 bytes; `address` → 20 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_account_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
    address: *const u8,
) -> c_int {
    if proof_data.is_null() || proof_len == 0 || state_root.is_null() || address.is_null() {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedBmtProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("SBMT proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };
    let mut addr = [0u8; 20];
    unsafe { std::ptr::copy_nonoverlapping(address, addr.as_mut_ptr(), 20) };

    match verify_account_proof(&proof, B256::from(root), Address::from(addr)) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("SBMT account proof: {e}")).into_code(),
    }
}

/// Like [`n42_verify_account_proof`], but binds to a `(address, slot)` storage entry.
///
/// `slot` is the 32-byte big-endian storage slot key.
///
/// # Safety
/// `proof_data` → `proof_len` bytes; `state_root` → 32 bytes; `address` → 20
/// bytes; `slot` → 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_storage_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
    address: *const u8,
    slot: *const u8,
) -> c_int {
    if proof_data.is_null()
        || proof_len == 0
        || state_root.is_null()
        || address.is_null()
        || slot.is_null()
    {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedBmtProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("SBMT proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };
    let mut addr = [0u8; 20];
    unsafe { std::ptr::copy_nonoverlapping(address, addr.as_mut_ptr(), 20) };
    let mut slot_be = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(slot, slot_be.as_mut_ptr(), 32) };

    match verify_storage_proof(
        &proof,
        B256::from(root),
        Address::from(addr),
        U256::from_be_bytes(slot_be),
    ) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("SBMT storage proof: {e}")).into_code(),
    }
}

/// Verifies a twig state proof against a block's combined twig state root.
///
/// `proof_data` is `bincode(ShardedTwigProof)` — exactly the bytes returned in
/// the `n42_twigProof` RPC response's `proofHex` field (hex-decoded).
///
/// Returns: `0` valid; `1` decode failed; `2` verification failed; `-1`
/// null/short arguments.
///
/// # Safety
/// `proof_data` → `proof_len` bytes; `state_root` → 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_twig_state_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
) -> c_int {
    if proof_data.is_null() || proof_len == 0 || state_root.is_null() {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedTwigProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("Twig proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };

    match verify_twig_state_proof(&proof, B256::from(root)) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("Twig proof: {e}")).into_code(),
    }
}

/// Like [`n42_verify_twig_state_proof`], but binds the proof to a queried account.
///
/// # Safety
/// `proof_data` → `proof_len` bytes; `state_root` → 32 bytes; `address` → 20 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_twig_account_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
    address: *const u8,
) -> c_int {
    if proof_data.is_null() || proof_len == 0 || state_root.is_null() || address.is_null() {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedTwigProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("Twig proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };
    let mut addr = [0u8; 20];
    unsafe { std::ptr::copy_nonoverlapping(address, addr.as_mut_ptr(), 20) };

    match verify_twig_account_proof(&proof, B256::from(root), Address::from(addr)) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("Twig account proof: {e}")).into_code(),
    }
}

/// Like [`n42_verify_twig_account_proof`], but binds to a `(address, slot)` storage entry.
///
/// # Safety
/// `proof_data` → `proof_len` bytes; `state_root` → 32 bytes; `address` → 20
/// bytes; `slot` → 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verify_twig_storage_proof(
    proof_data: *const u8,
    proof_len: usize,
    state_root: *const u8,
    address: *const u8,
    slot: *const u8,
) -> c_int {
    if proof_data.is_null()
        || proof_len == 0
        || state_root.is_null()
        || address.is_null()
        || slot.is_null()
    {
        return FfiError::InvalidData.into_code();
    }

    let proof_bytes = unsafe { std::slice::from_raw_parts(proof_data, proof_len) };
    let proof: ShardedTwigProof = match bincode::deserialize(proof_bytes) {
        Ok(p) => p,
        Err(e) => return FfiError::PacketDecode(format!("Twig proof decode: {e}")).into_code(),
    };

    let mut root = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(state_root, root.as_mut_ptr(), 32) };
    let mut addr = [0u8; 20];
    unsafe { std::ptr::copy_nonoverlapping(address, addr.as_mut_ptr(), 20) };
    let mut slot_be = [0u8; 32];
    unsafe { std::ptr::copy_nonoverlapping(slot, slot_be.as_mut_ptr(), 32) };

    match verify_twig_storage_proof(
        &proof,
        B256::from(root),
        Address::from(addr),
        U256::from_be_bytes(slot_be),
    ) {
        Ok(()) => 0,
        Err(e) => FfiError::VerifyFailed(format!("Twig storage proof: {e}")).into_code(),
    }
}

/// Gets the BLS12-381 public key (48 bytes) into `out_buf`.
///
/// Returns 0 on success, -1 on error.
///
/// # Safety
/// `ctx` must be valid. `out_buf` must have at least 48 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_get_pubkey(ctx: *mut VerifierContext, out_buf: *mut u8) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }

    unsafe { std::ptr::copy_nonoverlapping(ctx.pubkey_bytes.as_ptr(), out_buf, 48) }
    0
}

/// Gets verifier statistics as a null-terminated JSON string.
///
/// Returns bytes written (excluding null terminator), or -1 on error.
///
/// # Safety
/// `ctx` must be valid. `out_buf` must have at least `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_get_stats(
    ctx: *mut VerifierContext,
    out_buf: *mut c_char,
    buf_len: usize,
) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    if out_buf.is_null() {
        return FfiError::NullBuffer.into_code();
    }

    let stats = lock_or_recover(&ctx.stats);
    let avg_time = stats
        .total_verify_time_ms
        .checked_div(stats.blocks_verified)
        .unwrap_or(0);
    let success_rate = if stats.blocks_verified > 0 {
        (stats.success_count as f64 / stats.blocks_verified as f64 * 100.0) as u64
    } else {
        0
    };
    let dropped = {
        let conn_guard = lock_or_recover(&ctx.connection);
        conn_guard
            .as_ref()
            .map(|c| c.dropped_count.load(Ordering::Relaxed))
            .unwrap_or(0)
    };

    let json_str = serde_json::json!({
        "blocks_verified": stats.blocks_verified,
        "success_count": stats.success_count,
        "failure_count": stats.failure_count,
        "avg_time_ms": avg_time,
        "success_rate": success_rate,
        "dropped_packets": dropped,
    })
    .to_string();

    if json_str.len() + 1 > buf_len {
        return FfiError::BufferTooSmall {
            need: json_str.len() + 1,
            have: buf_len,
        }
        .into_code();
    }

    unsafe {
        std::ptr::copy_nonoverlapping(json_str.as_ptr(), out_buf as *mut u8, json_str.len());
        *out_buf.add(json_str.len()) = 0;
    }
    safe_cint(json_str.len())
}

/// Disconnects from the StarHub server.
///
/// Returns 0 on success, -2 if not connected.
///
/// # Safety
/// `ctx` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_disconnect(ctx: *mut VerifierContext) -> c_int {
    let ctx = match unsafe { ctx.as_ref() } {
        Some(c) => c,
        None => return FfiError::NullContext.into_code(),
    };

    let mut conn_guard = lock_or_recover(&ctx.connection);
    if let Some(conn) = conn_guard.take() {
        conn.connection.close(0u32.into(), b"disconnect");
        info!("disconnected from StarHub");
        0
    } else {
        FfiError::NotConnected.into_code()
    }
}

/// Frees the verifier context.
///
/// # Safety
/// `ctx` must be a valid pointer from `n42_verifier_init`, or null (no-op).
/// Must not be called more than once for the same pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn n42_verifier_free(ctx: *mut VerifierContext) {
    if ctx.is_null() {
        return;
    }
    let ctx = unsafe { Box::from_raw(ctx) };
    // Close QUIC and abort the recv task before dropping to prevent use-after-free.
    let mut guard = lock_or_recover(&ctx.connection);
    if let Some(conn) = guard.take() {
        conn.connection.close(0u32.into(), b"shutdown");
        conn._recv_task.abort();
    }
    drop(guard);
    info!("verifier context freed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_mobile::code_cache::CacheSyncMessage;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn test_verify_state_proof_roundtrip() {
        use n42_bmt_core::{EMPTY_HASH, Sbmt, ShardedBmtProof, shard_tree_path, shard_tree_root};

        // Build a single-shard SBMT proof from the engine (mirrors what the node's
        // n42_jmtProof RPC returns, bincode-encoded).
        let key = [0x05u8; 32];
        let si = (key[0] >> 4) as usize;
        let mut shard = Sbmt::new();
        shard.insert(key, b"acct-value");
        let mut roots = vec![EMPTY_HASH; 16];
        roots[si] = shard.root_hash();
        let combined = shard_tree_root(&roots);
        let proof = ShardedBmtProof {
            shard_index: si as u8,
            shard_root: roots[si],
            shard_path: shard_tree_path(&roots, si),
            inner: shard.prove(key),
            value: Some(b"acct-value".to_vec()),
        };
        let bytes = bincode::serialize(&proof).unwrap();

        // Valid proof against the correct root.
        let r = unsafe { n42_verify_state_proof(bytes.as_ptr(), bytes.len(), combined.as_ptr()) };
        assert_eq!(r, 0, "valid SBMT proof must verify");

        // Wrong root -> verification failure (code 2).
        let bad_root = [0xFFu8; 32];
        let r = unsafe { n42_verify_state_proof(bytes.as_ptr(), bytes.len(), bad_root.as_ptr()) };
        assert_eq!(r, 2, "wrong root must fail verification");

        // Undecodable proof -> decode error (code 1).
        let garbage = [0xDEu8, 0xAD, 0xBE, 0xEF];
        let r =
            unsafe { n42_verify_state_proof(garbage.as_ptr(), garbage.len(), combined.as_ptr()) };
        assert_eq!(r, 1, "undecodable proof must return decode error");

        // Null args -> -1.
        let r = unsafe { n42_verify_state_proof(std::ptr::null(), 0, combined.as_ptr()) };
        assert_eq!(r, -1);

        // A valid outer shard path must not let an oversized inner path panic
        // across this extern-C boundary (which would abort the host process).
        let mut oversized = proof;
        oversized.inner.siblings.resize(253, EMPTY_HASH);
        let bytes = bincode::serialize(&oversized).unwrap();
        let r = unsafe { n42_verify_state_proof(bytes.as_ptr(), bytes.len(), combined.as_ptr()) };
        assert_eq!(r, 2, "oversized proof must return verification failure");
    }

    #[test]
    fn test_verify_account_proof_binds_address() {
        use n42_bmt_core::{
            EMPTY_HASH, Sbmt, ShardedBmtProof, account_key, shard_index_for_key, shard_tree_path,
            shard_tree_root,
        };

        let addr = Address::repeat_byte(0xAB);
        let key = account_key(&addr.into_array());
        let si = shard_index_for_key(&key);
        let mut shard = Sbmt::new();
        shard.insert(key, b"acct-value");
        let mut roots = vec![EMPTY_HASH; 16];
        roots[si] = shard.root_hash();
        let combined = shard_tree_root(&roots);
        let proof = ShardedBmtProof {
            shard_index: si as u8,
            shard_root: roots[si],
            shard_path: shard_tree_path(&roots, si),
            inner: shard.prove(key),
            value: Some(b"acct-value".to_vec()),
        };
        let bytes = bincode::serialize(&proof).unwrap();

        // Bound to the correct address → valid.
        let r = unsafe {
            n42_verify_account_proof(
                bytes.as_ptr(),
                bytes.len(),
                combined.as_ptr(),
                addr.as_ptr(),
            )
        };
        assert_eq!(r, 0, "proof bound to its real address must verify");

        // Same proof, different queried address → rejected (code 2), even though
        // the unbound n42_verify_state_proof would accept it.
        let other = Address::repeat_byte(0xCD);
        let r = unsafe {
            n42_verify_account_proof(
                bytes.as_ptr(),
                bytes.len(),
                combined.as_ptr(),
                other.as_ptr(),
            )
        };
        assert_eq!(r, 2, "proof for a different account must be rejected");

        // Sanity: the unbound API still accepts it (documents why binding matters).
        let r = unsafe { n42_verify_state_proof(bytes.as_ptr(), bytes.len(), combined.as_ptr()) };
        assert_eq!(
            r, 0,
            "unbound verify accepts any internally-consistent proof"
        );
    }

    #[test]
    fn test_verify_twig_account_proof_binds_address() {
        use n42_bmt_core::{account_key, shard_index_for_key};
        use n42_twig_core::ShardedTwig;

        let addr = Address::repeat_byte(0xAB);
        let key = account_key(&addr.into_array());
        let mut tree = ShardedTwig::new();
        tree.set(key, b"twig-acct-value");
        let root = tree.root();
        let proof = tree.prove(&key).unwrap();
        let bytes = bincode::serialize(&proof).unwrap();

        let r = unsafe {
            n42_verify_twig_account_proof(bytes.as_ptr(), bytes.len(), root.as_ptr(), addr.as_ptr())
        };
        assert_eq!(r, 0, "twig proof bound to its real address must verify");

        let other = Address::repeat_byte(0xCD);
        let r = unsafe {
            n42_verify_twig_account_proof(
                bytes.as_ptr(),
                bytes.len(),
                root.as_ptr(),
                other.as_ptr(),
            )
        };
        assert_eq!(r, 2, "twig proof for a different account must be rejected");

        let r = unsafe { n42_verify_twig_state_proof(bytes.as_ptr(), bytes.len(), root.as_ptr()) };
        assert_eq!(
            r, 0,
            "unbound twig verify accepts internally-consistent proof"
        );

        let mut wrong_shard = proof.clone();
        wrong_shard.shard_index = (shard_index_for_key(&key) as u8) ^ 0x01;
        let wrong_shard_bytes = bincode::serialize(&wrong_shard).unwrap();
        let r = unsafe {
            n42_verify_twig_account_proof(
                wrong_shard_bytes.as_ptr(),
                wrong_shard_bytes.len(),
                root.as_ptr(),
                addr.as_ptr(),
            )
        };
        assert_eq!(r, 2, "wrong-shard twig proof must be rejected");

        let garbage = [0xDEu8, 0xAD, 0xBE, 0xEF];
        let r =
            unsafe { n42_verify_twig_state_proof(garbage.as_ptr(), garbage.len(), root.as_ptr()) };
        assert_eq!(r, 1, "undecodable twig proof must return decode error");

        let r = unsafe { n42_verify_twig_state_proof(std::ptr::null(), 0, root.as_ptr()) };
        assert_eq!(r, -1);
    }

    #[test]
    fn test_verify_twig_storage_proof_binds_slot() {
        use n42_bmt_core::storage_key;
        use n42_twig_core::ShardedTwig;

        let addr = Address::repeat_byte(0xEF);
        let slot = U256::from(42);
        let slot_be = slot.to_be_bytes::<32>();
        let key = storage_key(&addr.into_array(), &slot_be);
        let mut tree = ShardedTwig::new();
        tree.set(key, b"twig-storage-value");
        let root = tree.root();
        let proof = tree.prove(&key).unwrap();
        let bytes = bincode::serialize(&proof).unwrap();

        let r = unsafe {
            n42_verify_twig_storage_proof(
                bytes.as_ptr(),
                bytes.len(),
                root.as_ptr(),
                addr.as_ptr(),
                slot_be.as_ptr(),
            )
        };
        assert_eq!(
            r, 0,
            "twig storage proof bound to its real slot must verify"
        );

        let wrong_slot = U256::from(43).to_be_bytes::<32>();
        let r = unsafe {
            n42_verify_twig_storage_proof(
                bytes.as_ptr(),
                bytes.len(),
                root.as_ptr(),
                addr.as_ptr(),
                wrong_slot.as_ptr(),
            )
        };
        assert_eq!(
            r, 2,
            "twig storage proof for a different slot must be rejected"
        );
    }

    #[test]
    fn test_verify_stats_default() {
        let stats = VerifyStats::default();
        assert_eq!(stats.blocks_verified, 0);
        assert_eq!(stats.success_count, 0);
        assert_eq!(stats.failure_count, 0);
        assert_eq!(stats.total_verify_time_ms, 0);
    }

    #[test]
    fn test_last_verify_info_serialization() {
        let info = LastVerifyInfo {
            block_number: 42,
            block_hash: "0x1234".to_string(),
            computed_receipts_root: "0xaaaa".to_string(),
            tx_count: 10,
            witness_accounts: 5,
            uncached_bytecodes: 2,
            packet_size_bytes: 1024,
            verify_time_ms: 150,
            signature: "deadbeef".to_string(),
        };

        let json = serde_json::to_string(&info).expect("serialization should succeed");
        assert!(json.contains("\"block_number\":42"));
        assert!(json.contains("\"computed_receipts_root\":\"0xaaaa\""));
        assert!(json.contains("\"tx_count\":10"));
        assert!(json.contains("\"verify_time_ms\":150"));

        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed["block_number"], 42);
        assert_eq!(parsed["witness_accounts"], 5);
    }

    #[test]
    fn test_stats_json_format() {
        let stats = VerifyStats {
            blocks_verified: 100,
            success_count: 95,
            failure_count: 5,
            total_verify_time_ms: 15000,
        };
        let avg_time = stats.total_verify_time_ms / stats.blocks_verified;
        let success_rate =
            (stats.success_count as f64 / stats.blocks_verified as f64 * 100.0) as u64;
        let json = serde_json::json!({
            "blocks_verified": stats.blocks_verified,
            "success_count": stats.success_count,
            "failure_count": stats.failure_count,
            "avg_time_ms": avg_time,
            "success_rate": success_rate,
        })
        .to_string();
        assert!(json.contains("\"blocks_verified\":100"));
        assert!(json.contains("\"success_count\":95"));
        assert!(json.contains("\"failure_count\":5"));
        assert!(json.contains("\"avg_time_ms\":150"));
        assert!(json.contains("\"success_rate\":95"));
    }

    #[test]
    fn test_safe_cint_normal() {
        assert_eq!(safe_cint(0), 0);
        assert_eq!(safe_cint(100), 100);
        assert_eq!(safe_cint(c_int::MAX as usize), c_int::MAX);
    }

    #[test]
    fn test_apply_cache_sync() {
        use alloy_primitives::{B256, Bytes};

        let cache = Mutex::new(CodeCache::new(100));
        let h1 = B256::with_last_byte(0x01);
        let h2 = B256::with_last_byte(0x02);
        let h3 = B256::with_last_byte(0x03);

        let msg = CacheSyncMessage {
            codes: vec![
                (h1, Bytes::from(vec![0x60, 0x00])),
                (h2, Bytes::from(vec![0x60, 0x01])),
            ],
            evict_hints: vec![h3],
        };
        let (added, evicted) = apply_cache_sync(msg, &cache);
        assert_eq!(added, 2);
        assert_eq!(evicted, 1);

        let mut guard = lock_or_recover(&cache);
        assert!(guard.get(&h1).is_some());
        assert!(guard.get(&h2).is_some());
        assert_eq!(guard.len(), 2);
        drop(guard);

        let msg2 = CacheSyncMessage {
            codes: vec![],
            evict_hints: vec![h1],
        };
        let (added2, evicted2) = apply_cache_sync(msg2, &cache);
        assert_eq!(added2, 0);
        assert_eq!(evicted2, 1);

        let mut guard = lock_or_recover(&cache);
        assert!(guard.get(&h1).is_none());
        assert_eq!(guard.len(), 1);
    }

    #[test]
    fn test_safe_cint_overflow() {
        assert_eq!(safe_cint(c_int::MAX as usize + 1), -1);
        assert_eq!(safe_cint(usize::MAX), -1);
    }

    #[test]
    fn test_init_and_free() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_init_creates_valid_pubkey() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let mut pubkey = [0u8; 48];
        let result = unsafe { n42_get_pubkey(ctx, pubkey.as_mut_ptr()) };
        assert_eq!(result, 0);
        assert_ne!(pubkey, [0u8; 48]);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_get_stats_json_valid() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let mut buf = vec![0u8; 4096];
        let len = unsafe { n42_get_stats(ctx, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        assert!(len > 0);
        let json_str = std::str::from_utf8(&buf[..len as usize]).expect("valid UTF-8");
        let parsed: serde_json::Value = serde_json::from_str(json_str).expect("valid JSON");
        assert_eq!(parsed["blocks_verified"], 0);
        assert_eq!(parsed["success_count"], 0);
        assert_eq!(parsed["failure_count"], 0);
        assert_eq!(parsed["avg_time_ms"], 0);
        assert_eq!(parsed["success_rate"], 0);
        assert_eq!(parsed["dropped_packets"], 0);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_disconnect_when_not_connected() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_disconnect(ctx) };
        assert_eq!(result, -2);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_connect_null_ctx() {
        let host = std::ffi::CString::new("127.0.0.1").unwrap();
        let result = unsafe {
            n42_connect(
                std::ptr::null_mut(),
                host.as_ptr(),
                9443,
                std::ptr::null(),
                0,
            )
        };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_poll_null_ctx() {
        let mut buf = [0u8; 1024];
        let result = unsafe { n42_poll_packet(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len()) };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_verify_null_ctx() {
        let data = [0u8; 64];
        let result =
            unsafe { n42_verify_and_send(std::ptr::null_mut(), data.as_ptr(), data.len()) };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_get_pubkey_null_ctx() {
        let mut buf = [0u8; 48];
        let result = unsafe { n42_get_pubkey(std::ptr::null_mut(), buf.as_mut_ptr()) };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_get_stats_null_ctx() {
        let mut buf = [0u8; 1024];
        let result = unsafe {
            n42_get_stats(
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
            )
        };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_last_verify_info_null_ctx() {
        let mut buf = [0u8; 1024];
        let result = unsafe {
            n42_last_verify_info(
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
            )
        };
        assert_eq!(result, -1);
    }

    #[test]
    fn test_free_null_ctx() {
        unsafe { n42_verifier_free(std::ptr::null_mut()) };
    }

    #[test]
    fn test_connect_invalid_cert_hash_len() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let host = std::ffi::CString::new("127.0.0.1").unwrap();
        let fake_hash = [0u8; 16];
        let result = unsafe { n42_connect(ctx, host.as_ptr(), 9443, fake_hash.as_ptr(), 16) };
        assert_eq!(result, -4);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_connect_null_cert_hash_dev_mode() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let host = std::ffi::CString::new("127.0.0.1").unwrap();
        let result = unsafe { n42_connect(ctx, host.as_ptr(), 19999, std::ptr::null(), 0) };
        assert_eq!(result, -5);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_connect_null_host() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_connect(ctx, std::ptr::null(), 9443, std::ptr::null(), 0) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_connect_invalid_utf8_host() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let invalid_host = [0xFFu8, 0x00];
        let result = unsafe {
            n42_connect(
                ctx,
                invalid_host.as_ptr() as *const c_char,
                9443,
                std::ptr::null(),
                0,
            )
        };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_poll_packet_null_outbuf() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_poll_packet(ctx, std::ptr::null_mut(), 1024) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_verify_null_data() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_verify_and_send(ctx, std::ptr::null(), 10) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_verify_zero_len() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let data = [0u8; 1];
        let result = unsafe { n42_verify_and_send(ctx, data.as_ptr(), 0) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_get_pubkey_null_outbuf() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_get_pubkey(ctx, std::ptr::null_mut()) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_last_verify_info_null_outbuf() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let result = unsafe { n42_last_verify_info(ctx, std::ptr::null_mut(), 1024) };
        assert_eq!(result, -1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_poll_packet_not_connected() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let mut buf = [0u8; 1024];
        let result = unsafe { n42_poll_packet(ctx, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(result, -2);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_last_verify_info_no_data() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let mut buf = [0u8; 4096];
        let result =
            unsafe { n42_last_verify_info(ctx, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        assert_eq!(result, 0);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_get_stats_buffer_too_small() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let mut buf = [0u8; 2];
        let result = unsafe { n42_get_stats(ctx, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        assert_eq!(result, -3);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_verify_garbage_data() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let garbage = [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];
        let result = unsafe { n42_verify_and_send(ctx, garbage.as_ptr(), garbage.len()) };
        assert_eq!(result, 1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_last_verify_info_buffer_too_small() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let ctx_ref = unsafe { &*ctx };
        *lock_or_recover(&ctx_ref.last_info) = Some(LastVerifyInfo {
            block_number: 1,
            block_hash: "0x00".into(),
            computed_receipts_root: "0x00".into(),
            tx_count: 0,
            witness_accounts: 0,
            uncached_bytecodes: 0,
            packet_size_bytes: 0,
            verify_time_ms: 0,
            signature: "00".into(),
        });
        let mut buf = [0u8; 2];
        let result =
            unsafe { n42_last_verify_info(ctx, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        assert_eq!(result, -3);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_pinned_cert_dev_mode_accepts_any() {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        use transport::PinnedCertVerification;

        let cert = CertificateDer::from(b"arbitrary DER data for dev mode test".to_vec());
        let verifier = PinnedCertVerification {
            expected_hash: None,
        };
        let result = verifier.verify_server_cert(
            &cert,
            &[],
            &ServerName::try_from("n42-starhub").unwrap(),
            &[],
            UnixTime::now(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_pinned_cert_hash_match() {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        use sha2::{Digest, Sha256};
        use transport::PinnedCertVerification;

        let cert_bytes = b"test certificate DER data";
        let cert = CertificateDer::from(cert_bytes.to_vec());
        let expected: [u8; 32] = Sha256::digest(cert_bytes).into();
        let verifier = PinnedCertVerification {
            expected_hash: Some(expected),
        };
        let result = verifier.verify_server_cert(
            &cert,
            &[],
            &ServerName::try_from("n42-starhub").unwrap(),
            &[],
            UnixTime::now(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_pinned_cert_hash_mismatch() {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        use transport::PinnedCertVerification;

        let cert = CertificateDer::from(b"test certificate DER data".to_vec());
        let verifier = PinnedCertVerification {
            expected_hash: Some([0xAA; 32]),
        };
        let result = verifier.verify_server_cert(
            &cert,
            &[],
            &ServerName::try_from("n42-starhub").unwrap(),
            &[],
            UnixTime::now(),
        );
        assert!(result.is_err());
        assert!(format!("{}", result.unwrap_err()).contains("certificate hash mismatch"));
    }

    #[test]
    fn test_queue_overflow_drops_oldest() {
        use context::MAX_PENDING_PACKETS;

        let pending = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_PENDING_PACKETS)));
        let dropped = Arc::new(AtomicU64::new(0));

        {
            let mut q = pending.lock().unwrap();
            for i in 0..MAX_PENDING_PACKETS {
                q.push_back(vec![i as u8]);
            }
        }
        {
            let mut q = pending.lock().unwrap();
            if q.len() >= MAX_PENDING_PACKETS {
                dropped.fetch_add(1, Ordering::Relaxed);
                q.pop_front();
            }
            q.push_back(vec![0xFF]);
        }

        let q = pending.lock().unwrap();
        assert_eq!(q.len(), MAX_PENDING_PACKETS);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(q.front().unwrap()[0], 1);
        assert_eq!(q.back().unwrap()[0], 0xFF);
    }

    #[test]
    fn test_mutex_poison_recovery() {
        let mutex = Mutex::new(42u32);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("intentional");
        }));
        assert!(mutex.is_poisoned());
        let guard = lock_or_recover(&mutex);
        assert_eq!(*guard, 42);
    }

    #[test]
    fn test_concurrent_stats_updates() {
        let stats = Arc::new(Mutex::new(VerifyStats::default()));
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let stats = stats.clone();
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        let mut s = lock_or_recover(&stats);
                        s.blocks_verified += 1;
                        if i % 2 == 0 {
                            s.success_count += 1;
                        } else {
                            s.failure_count += 1;
                        }
                        s.total_verify_time_ms += 10;
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let s = stats.lock().unwrap();
        assert_eq!(s.blocks_verified, 400);
        assert_eq!(s.success_count + s.failure_count, 400);
    }

    #[test]
    fn test_is_v2_wire_format_detection() {
        assert!(is_v2_wire_format(&[0x4E, 0x32, 0x01, 0x00]));
        assert!(is_v2_wire_format(&[0x4E, 0x32, 0x01, 0x00, 0xDE, 0xAD]));
        assert!(is_v2_wire_format(&[0x4E, 0x32]));
        assert!(!is_v2_wire_format(&[0xDE, 0xAD, 0xBE, 0xEF]));
        assert!(!is_v2_wire_format(&[0x00, 0x00, 0x00, 0x00]));
        assert!(!is_v2_wire_format(&[0x4E]));
        assert!(!is_v2_wire_format(&[]));
    }

    #[test]
    fn test_verify_v2_packet_enters_v2_path() {
        let ctx = unsafe { n42_verifier_init(4242) };
        assert!(!ctx.is_null());
        let v2_packet = [0x4E, 0x32, 0x01, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
        let result = unsafe { n42_verify_and_send(ctx, v2_packet.as_ptr(), v2_packet.len()) };
        assert_eq!(result, 1);
        let v1_packet = [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];
        let result = unsafe { n42_verify_and_send(ctx, v1_packet.as_ptr(), v1_packet.len()) };
        assert_eq!(result, 1);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_cache_sync_v2_decode() {
        use alloy_primitives::B256;
        use n42_mobile::code_cache::encode_cache_sync;

        let cache = Mutex::new(CodeCache::new(100));
        let h1 = B256::with_last_byte(0x01);
        let h2 = B256::with_last_byte(0x02);
        let msg = CacheSyncMessage {
            codes: vec![
                (h1, alloy_primitives::Bytes::from(vec![0x60, 0x00])),
                (h2, alloy_primitives::Bytes::from(vec![0x60, 0x01])),
            ],
            evict_hints: vec![],
        };
        let encoded = encode_cache_sync(&msg);
        assert!(is_v2_wire_format(&encoded));

        let decoded =
            n42_mobile::code_cache::decode_cache_sync(&encoded).expect("V2 decode should succeed");
        assert_eq!(decoded.codes.len(), 2);
        assert_eq!(decoded.evict_hints.len(), 0);

        let (added, evicted) = apply_cache_sync(decoded, &cache);
        assert_eq!(added, 2);
        assert_eq!(evicted, 0);

        let mut guard = lock_or_recover(&cache);
        assert!(guard.get(&h1).is_some());
        assert!(guard.get(&h2).is_some());
    }

    #[test]
    fn test_ffi_error_codes_distinct() {
        assert_eq!(FfiError::NullContext.into_code(), -1);
        assert_eq!(FfiError::NullBuffer.into_code(), -1);
        assert_eq!(FfiError::NullHost.into_code(), -1);
        assert_eq!(FfiError::InvalidData.into_code(), -1);
        assert_eq!(FfiError::NotConnected.into_code(), -2);
        assert_eq!(
            FfiError::BufferTooSmall {
                need: 100,
                have: 10
            }
            .into_code(),
            -3
        );
        assert_eq!(FfiError::InvalidCertHashLen(16).into_code(), -4);
        assert_eq!(FfiError::ConnectFailed("test".into()).into_code(), -5);
        assert_eq!(FfiError::PacketDecode("test".into()).into_code(), 1);
        assert_eq!(FfiError::VerifyFailed("test".into()).into_code(), 2);
        assert_eq!(FfiError::SerializeFailed("test".into()).into_code(), 3);
        assert_eq!(FfiError::RecordRefused("test".into()).into_code(), 4);
        assert_eq!(FfiError::RecordIo("test".into()).into_code(), 5);
        assert_eq!(FfiError::RecordState("test".into()).into_code(), -6);
        assert_eq!(FfiError::RecordSetupIo("test".into()).into_code(), -7);
        assert_eq!(FfiError::RecordFloorRequired("test".into()).into_code(), 6);
        assert_eq!(FfiError::RecordVersion("test".into()).into_code(), -10);
        assert_eq!(FfiError::InvalidKey("test".into()).into_code(), -8);
        assert_eq!(FfiError::Internal("test".into()).into_code(), -9);
    }

    // ── signed-height record through the FFI ──

    fn gen_key() -> [u8; 32] {
        let mut sk = [0u8; 32];
        assert_eq!(unsafe { n42_generate_secret_key(sk.as_mut_ptr()) }, 0);
        sk
    }

    fn init_with_key(
        chain_id: u64,
        genesis: [u8; 32],
        sk: &[u8; 32],
        dir: &std::path::Path,
    ) -> *mut VerifierContext {
        let cdir = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();
        unsafe {
            n42_verifier_init_with_key(chain_id, genesis.as_ptr(), sk.as_ptr(), cdir.as_ptr())
        }
    }

    fn record_info(ctx: *mut VerifierContext) -> serde_json::Value {
        let mut buf = vec![0 as c_char; 1024];
        let len = unsafe { n42_signed_record_info(ctx, buf.as_mut_ptr(), buf.len()) };
        assert!(len > 0);
        let bytes: Vec<u8> = buf[..len as usize].iter().map(|c| *c as u8).collect();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sign(
        ctx: *mut VerifierContext,
        height: u64,
        hash: u8,
    ) -> Result<VerificationReceipt, c_int> {
        sign_with_root(ctx, height, hash, 0xee)
    }

    fn sign_with_root(
        ctx: *mut VerifierContext,
        height: u64,
        hash: u8,
        receipts_root: u8,
    ) -> Result<VerificationReceipt, c_int> {
        let ctx = unsafe { ctx.as_ref() }.unwrap();
        authorize_and_sign(
            ctx,
            B256::repeat_byte(hash),
            height,
            B256::repeat_byte(receipts_root),
            1,
        )
        .map_err(FfiError::into_code)
    }

    fn init_with_key_ex(
        chain_id: u64,
        genesis: [u8; 32],
        sk: &[u8; 32],
        dir: &std::path::Path,
    ) -> (*mut VerifierContext, c_int) {
        let cdir = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();
        let mut err: c_int = 99;
        let ctx = unsafe {
            n42_verifier_init_with_key_ex(
                chain_id,
                genesis.as_ptr(),
                sk.as_ptr(),
                cdir.as_ptr(),
                &mut err,
            )
        };
        (ctx, err)
    }

    #[test]
    fn test_init_with_key_rejects_bad_args() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let g = [9u8; 32];
        let cdir = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
        unsafe {
            assert!(
                n42_verifier_init_with_key(1, std::ptr::null(), sk.as_ptr(), cdir.as_ptr())
                    .is_null()
            );
            assert!(
                n42_verifier_init_with_key(1, g.as_ptr(), std::ptr::null(), cdir.as_ptr())
                    .is_null()
            );
            assert!(
                n42_verifier_init_with_key(1, g.as_ptr(), sk.as_ptr(), std::ptr::null()).is_null()
            );
            // Scalar above the curve order is not a valid secret key.
            let bad = [0xffu8; 32];
            assert!(
                n42_verifier_init_with_key(1, g.as_ptr(), bad.as_ptr(), cdir.as_ptr()).is_null()
            );
            assert_eq!(n42_generate_secret_key(std::ptr::null_mut()), -1);
            assert_eq!(n42_set_signed_floor(std::ptr::null_mut(), 1), -1);
            let mut b = [0 as c_char; 8];
            assert_eq!(
                n42_signed_record_info(std::ptr::null_mut(), b.as_mut_ptr(), 8),
                -1
            );
        }
    }

    #[test]
    fn test_ffi_restored_key_then_sign_above_floor() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert!(!ctx.is_null());
        let info = record_info(ctx);
        assert_eq!(info["load"], "missing");
        assert_eq!(info["floor_pending"], true);
        assert_eq!(info["persistent"], true);
        // Restored key: the first verified block sets the floor and is refused.
        assert_eq!(sign(ctx, 1000, 1).unwrap_err(), 4);
        assert_eq!(record_info(ctx)["signed_floor"], 1000);
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 5) }, -6);
        let receipt = sign(ctx, 1001, 1).unwrap();
        receipt.verify_signature().unwrap();
        // Idempotent re-send; different hash refused; lower height refused.
        sign(ctx, 1001, 1).unwrap();
        assert_eq!(sign(ctx, 1001, 2).unwrap_err(), 4);
        assert_eq!(sign(ctx, 999, 3).unwrap_err(), 4);
        unsafe { n42_verifier_free(ctx) };

        // Same key, chain and genesis: the record is loaded, not restored.
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        let info = record_info(ctx);
        assert_eq!(info["load"], "loaded");
        assert_eq!(info["last_signed_height"], 1001);
        assert_eq!(sign(ctx, 1001, 2).unwrap_err(), 4);
        sign(ctx, 1001, 1).unwrap();
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_ffi_explicit_restore_floor() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = init_with_key(4242, [9u8; 32], &gen_key(), dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 50) }, 0);
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 60) }, -6);
        assert_eq!(sign(ctx, 50, 1).unwrap_err(), 4);
        sign(ctx, 51, 1).unwrap();
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_ffi_second_key_and_chain_independent() {
        let dir = tempfile::tempdir().unwrap();
        let (sk_a, sk_b) = (gen_key(), gen_key());
        let a = init_with_key(4242, [9u8; 32], &sk_a, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(a, 0) }, 0);
        sign(a, 10, 1).unwrap();
        // The same record cannot be opened twice in one process.
        assert!(init_with_key(4242, [9u8; 32], &sk_a, dir.path()).is_null());

        for (chain, g, sk) in [
            (4242, [9u8; 32], &sk_b),
            (4243, [9u8; 32], &sk_a),
            (4242, [8u8; 32], &sk_a),
        ] {
            let other = init_with_key(chain, g, sk, dir.path());
            assert!(!other.is_null());
            let info = record_info(other);
            assert_eq!(info["load"], "missing");
            assert_ne!(info["record_id"], record_info(a)["record_id"]);
            assert_eq!(unsafe { n42_set_signed_floor(other, 0) }, 0);
            sign(other, 10, 2).unwrap();
            unsafe { n42_verifier_free(other) };
        }
        // Record a is untouched.
        assert_eq!(sign(a, 10, 2).unwrap_err(), 4);
        sign(a, 10, 1).unwrap();
        unsafe { n42_verifier_free(a) };
    }

    #[test]
    fn test_ffi_record_write_failure_releases_no_signature() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = init_with_key(4242, [9u8; 32], &gen_key(), dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 0) }, 0);
        lock_or_recover(&unsafe { ctx.as_ref() }.unwrap().record).fail_before_rename = true;
        assert_eq!(sign(ctx, 1, 1).unwrap_err(), 5);
        unsafe { n42_verifier_free(ctx) };
    }

    #[test]
    fn test_legacy_init_has_ephemeral_record() {
        let ctx = unsafe { n42_verifier_init(4242) };
        let info = record_info(ctx);
        assert_eq!(info["load"], "ephemeral");
        assert_eq!(info["persistent"], false);
        assert_eq!(info["floor_pending"], false);
        sign(ctx, 7, 1).unwrap();
        assert_eq!(sign(ctx, 7, 2).unwrap_err(), 4);
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 1) }, -6);
        let mut small = [0 as c_char; 4];
        assert_eq!(
            unsafe { n42_signed_record_info(ctx, small.as_mut_ptr(), 4) },
            -3
        );
        unsafe { n42_verifier_free(ctx) };
    }

    /// L3: the `_ex` init reports why it failed.
    #[test]
    fn test_init_with_key_ex_error_codes() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let g = [9u8; 32];
        let cdir = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
        let mut err: c_int = 99;
        unsafe {
            assert!(
                n42_verifier_init_with_key_ex(
                    1,
                    std::ptr::null(),
                    sk.as_ptr(),
                    cdir.as_ptr(),
                    &mut err
                )
                .is_null()
            );
            assert_eq!(err, -1);
            let bad = [0xffu8; 32];
            assert!(
                n42_verifier_init_with_key_ex(1, g.as_ptr(), bad.as_ptr(), cdir.as_ptr(), &mut err)
                    .is_null()
            );
            assert_eq!(err, -8);
            let empty = std::ffi::CString::new("").unwrap();
            assert!(
                n42_verifier_init_with_key_ex(1, g.as_ptr(), sk.as_ptr(), empty.as_ptr(), &mut err)
                    .is_null()
            );
            assert_eq!(err, -1);
        }
        let (ctx, err) = init_with_key_ex(1, g, &sk, dir.path());
        assert!(!ctx.is_null());
        assert_eq!(err, 0);
        // Already open: record state, through the same or another directory.
        let (second, err) = init_with_key_ex(1, g, &sk, dir.path());
        assert!(second.is_null());
        assert_eq!(err, -6);
        let other_dir = tempfile::tempdir().unwrap();
        let (second, err) = init_with_key_ex(1, g, &sk, other_dir.path());
        assert!(second.is_null());
        assert_eq!(err, -6);
        unsafe { n42_verifier_free(ctx) };
    }

    /// M3: two contexts for one key through two directories would each sign
    /// their own hash at a height; the second open is refused.
    #[test]
    fn test_ffi_same_key_two_directories_refused() {
        let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sk = gen_key();
        let a = init_with_key(4242, [9u8; 32], &sk, dir_a.path());
        assert_eq!(unsafe { n42_set_signed_floor(a, 0) }, 0);
        sign(a, 10, 0xaa).unwrap();
        assert!(init_with_key(4242, [9u8; 32], &sk, dir_b.path()).is_null());
        unsafe { n42_verifier_free(a) };
    }

    /// M2: the same header with another receipts root is a second message.
    #[test]
    fn test_ffi_same_hash_other_receipts_root_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 0) }, 0);
        let first = sign_with_root(ctx, 10, 1, 0xe1).unwrap();
        assert_eq!(sign_with_root(ctx, 10, 1, 0xe2).unwrap_err(), 4);
        // The identical message is re-signed, to the same signature.
        let again = sign_with_root(ctx, 10, 1, 0xe1).unwrap();
        assert_eq!(first.signature.to_bytes(), again.signature.to_bytes());
        unsafe { n42_verifier_free(ctx) };
        // Still refused after a restart.
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(record_info(ctx)["format_version"], 2);
        assert_eq!(sign_with_root(ctx, 10, 1, 0xe2).unwrap_err(), 4);
        sign_with_root(ctx, 10, 1, 0xe1).unwrap();
        unsafe { n42_verifier_free(ctx) };
    }

    /// Two threads sign through one context: no height gets two messages.
    #[test]
    fn test_ffi_two_threads_one_context_never_sign_two_hashes() {
        const HEIGHTS: u64 = 48;
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 0) }, 0);
        let addr = ctx as usize;
        let start = std::sync::Barrier::new(2);
        // Each thread offers its own hash at every height.
        let signed: Vec<Vec<u64>> = std::thread::scope(|s| {
            let handles: Vec<_> = [1u8, 2u8]
                .into_iter()
                .map(|hash| {
                    let start = &start;
                    s.spawn(move || {
                        let ctx = addr as *mut VerifierContext;
                        start.wait();
                        (1..=HEIGHTS)
                            .filter(|h| match sign(ctx, *h, hash) {
                                Ok(receipt) => {
                                    assert_eq!(receipt.block_hash, B256::repeat_byte(hash));
                                    receipt.verify_signature().unwrap();
                                    true
                                }
                                Err(code) => {
                                    assert_eq!(code, 4);
                                    false
                                }
                            })
                            .collect::<Vec<u64>>()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let (by_1, by_2) = (&signed[0], &signed[1]);
        assert!(
            by_1.iter().all(|h| !by_2.contains(h)),
            "a height was signed with two hashes: {by_1:?} / {by_2:?}"
        );
        assert!(by_1.len() + by_2.len() >= 1);
        assert_eq!(
            record_info(ctx)["entries"],
            (by_1.len() + by_2.len()) as u64
        );
        unsafe { n42_verifier_free(ctx) };

        // The durable record agrees with what each thread was given.
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        for (winner, loser, heights) in [(1u8, 2u8, by_1), (2u8, 1u8, by_2)] {
            for h in heights {
                assert_eq!(sign(ctx, *h, loser).unwrap_err(), 4);
                sign(ctx, *h, winner).unwrap();
            }
        }
        unsafe { n42_verifier_free(ctx) };
    }

    /// H1 through the FFI: an unreadable record yields no context at all, so
    /// nothing can be signed, and the record is intact once it is readable.
    #[cfg(unix)]
    #[test]
    fn test_ffi_unreadable_record_fails_init_then_sign_is_still_bound() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 999) }, 0);
        for h in 1000..=1010 {
            sign(ctx, h, 0xaa).unwrap();
        }
        unsafe { n42_verifier_free(ctx) };
        let rec = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "rec"))
            .unwrap();
        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&rec).is_ok() {
            // Running as root: mode bits do not make the file unreadable.
            return;
        }
        let (ctx, err) = init_with_key_ex(4242, [9u8; 32], &sk, dir.path());
        assert!(ctx.is_null());
        assert_eq!(err, -7);
        assert!(init_with_key(4242, [9u8; 32], &sk, dir.path()).is_null());

        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        let info = record_info(ctx);
        assert_eq!(info["load"], "loaded");
        assert_eq!(info["signed_floor"], 999);
        assert_eq!(info["entries"], 11);
        // The probe from the review: 1005, then 1006 with another hash.
        assert_eq!(sign(ctx, 1005, 0xbb).unwrap_err(), 4);
        assert_eq!(sign(ctx, 1006, 0xbb).unwrap_err(), 4);
        sign(ctx, 1011, 0xbb).unwrap();
        unsafe { n42_verifier_free(ctx) };
    }

    // ── M1: the V1 packet's block number must be the header's ──

    fn v1_packet(header_number: u64, labelled: u64) -> Vec<u8> {
        use alloy_rlp::Encodable;
        // An empty post-Cancun block that the dev chain spec executes.
        let header = alloy_consensus::Header {
            number: header_number,
            timestamp: 1,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(alloy_consensus::constants::EMPTY_WITHDRAWALS),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            // EIP-7685: sha256 of no requests.
            requests_hash: Some(B256::from_slice(&Sha256::digest([]))),
            ..Default::default()
        };
        let mut rlp = Vec::new();
        header.encode(&mut rlp);
        let packet = n42_mobile::packet::VerificationPacket {
            block_hash: header.hash_slow(),
            block_number: labelled,
            parent_hash: header.parent_hash,
            state_root: header.state_root,
            transactions_root: header.transactions_root,
            timestamp: header.timestamp,
            gas_limit: header.gas_limit,
            beneficiary: header.beneficiary,
            header_rlp: rlp.into(),
            transactions: vec![],
            witness_accounts: vec![],
            uncached_bytecodes: vec![],
            lowest_block_number: None,
            block_hashes: vec![],
        };
        n42_mobile::packet::encode_packet(&packet).unwrap()
    }

    #[test]
    fn test_v1_block_number_must_match_header() {
        use alloy_rlp::Encodable;
        let header = alloy_consensus::Header {
            number: 7,
            ..Default::default()
        };
        let mut rlp = Vec::new();
        header.encode(&mut rlp);
        assert_eq!(v1_block_number(7, &rlp).unwrap(), 7);
        for label in [0, 6, 8, u64::MAX] {
            let err = v1_block_number(label, &rlp).unwrap_err();
            assert!(matches!(err, FfiError::VerifyFailed(_)));
            assert!(err.to_string().contains("does not match header number 7"));
        }
        assert!(matches!(
            v1_block_number(7, &[0xff, 0xfe]),
            Err(FfiError::VerifyFailed(_))
        ));
    }

    #[test]
    fn test_verify_and_send_refuses_v1_number_mismatch() {
        let ctx = unsafe { n42_verifier_init(4242) };
        // A valid header at height 7, labelled 2^64-1 (the review's probe) and 8.
        for label in [u64::MAX, 8] {
            let bytes = v1_packet(7, label);
            assert!(!is_v2_wire_format(&bytes));
            assert_eq!(
                unsafe { n42_verify_and_send(ctx, bytes.as_ptr(), bytes.len()) },
                2
            );
        }
        // Nothing was recorded or signed.
        let info = record_info(ctx);
        assert_eq!(info["entries"], 0);
        assert!(info["last_signed_height"].is_null());
        // The correctly labelled packet is not stopped by the number check:
        // it is verified, recorded at the header's height and signed.
        let bytes = v1_packet(7, 7);
        let code = unsafe { n42_verify_and_send(ctx, bytes.as_ptr(), bytes.len()) };
        assert_eq!(code, 0);
        assert_eq!(record_info(ctx)["last_signed_height"], 7);
        unsafe { n42_verifier_free(ctx) };
    }

    /// N2 through the FFI: after a corrupt record the first block does not
    /// set the floor; code 6 until the app sets it, also after a restart.
    #[test]
    fn test_ffi_corrupt_record_requires_explicit_floor() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 999) }, 0);
        for h in 1000..=1010 {
            sign(ctx, h, 0xaa).unwrap();
        }
        unsafe { n42_verifier_free(ctx) };
        let rec = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "rec"))
            .unwrap();
        // The review's probe: the file shortened by one byte.
        let bytes = std::fs::read(&rec).unwrap();
        std::fs::write(&rec, &bytes[..bytes.len() - 1]).unwrap();

        for _restart in 0..2 {
            let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
            let info = record_info(ctx);
            assert_eq!(info["load"], "corrupt");
            assert_eq!(info["floor_required"], true);
            assert_eq!(info["floor_pending"], true);
            assert_eq!(info["salvaged_min_floor"], 1010);
            assert_eq!(sign(ctx, 1000, 0xbb).unwrap_err(), 6);
            assert_eq!(sign(ctx, 1005, 0xbb).unwrap_err(), 6);
            assert_eq!(sign(ctx, 2000, 0xbb).unwrap_err(), 6);
            assert!(record_info(ctx)["signed_floor"].is_null());
            unsafe { n42_verifier_free(ctx) };
        }
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        // A floor below the salvaged height is raised to it.
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 1003) }, 0);
        let info = record_info(ctx);
        assert_eq!(info["signed_floor"], 1010);
        assert_eq!(info["floor_required"], false);
        assert_eq!(sign(ctx, 1005, 0xbb).unwrap_err(), 4);
        assert_eq!(sign(ctx, 1010, 0xbb).unwrap_err(), 4);
        sign(ctx, 1011, 0xbb).unwrap();
        unsafe { n42_verifier_free(ctx) };
    }

    /// N4 through the FFI: a newer record format has its own code.
    #[test]
    fn test_ffi_newer_record_version_fails_init() {
        let dir = tempfile::tempdir().unwrap();
        let sk = gen_key();
        let ctx = init_with_key(4242, [9u8; 32], &sk, dir.path());
        assert_eq!(unsafe { n42_set_signed_floor(ctx, 0) }, 0);
        sign(ctx, 1, 1).unwrap();
        unsafe { n42_verifier_free(ctx) };
        let rec = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "rec"))
            .unwrap();
        let mut bytes = std::fs::read(&rec).unwrap();
        bytes.truncate(bytes.len() - 32);
        bytes[7] = 3;
        let sum = Sha256::digest(&bytes);
        bytes.extend_from_slice(&sum);
        std::fs::write(&rec, &bytes).unwrap();
        let (ctx, err) = init_with_key_ex(4242, [9u8; 32], &sk, dir.path());
        assert!(ctx.is_null());
        assert_eq!(err, -10);
        assert_eq!(std::fs::read(&rec).unwrap(), bytes);
    }
}
