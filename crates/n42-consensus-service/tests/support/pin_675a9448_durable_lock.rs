//! The pin's `load_durable_lock`, frozen: the text of
//! `crates/n42-consensus-service/src/persistence.rs` at 675a9448 (identical
//! at 1e35881, 2d323a1 and main d29f7f70), copied verbatim. The tree's own
//! `load_durable_lock` reads the AM50 1b lock extension since then; the
//! rollback tests run this copy, and `view_entry_journal.rs` checks its text
//! against the pin's hash.

use n42_primitives::consensus::QuorumCertificate;
use std::io;
use std::path::{Path, PathBuf};

const DURABLE_LOCK_MAGIC: &[u8; 4] = b"N42L";

/// Path of the durable lock kept beside the vote log.
pub fn durable_lock_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name("locked_qc.bin")
}

/// Loads the lock recorded before the last R2 vote, if any. An unreadable file
/// is an error: guessing here could release a lock a CommitVote relied on.
pub fn load_durable_lock(vote_log_path: &Path) -> io::Result<Option<QuorumCertificate>> {
    let path = durable_lock_path(vote_log_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("durable lock {}: {reason}", path.display()),
        )
    };
    let body = bytes
        .strip_prefix(DURABLE_LOCK_MAGIC)
        .ok_or_else(|| invalid("bad magic"))?;
    if body.len() < 32 {
        return Err(invalid("truncated"));
    }
    let (checksum, encoded) = body.split_at(32);
    if blake3::hash(encoded).as_bytes() != checksum {
        return Err(invalid("checksum mismatch"));
    }
    bincode::deserialize(encoded)
        .map(Some)
        .map_err(|e| invalid(&e.to_string()))
}
