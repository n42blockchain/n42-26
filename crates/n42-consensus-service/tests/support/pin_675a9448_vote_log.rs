//! The pin's `load_vote_log` and `classify_journal`, frozen: the text of
//! `crates/n42-consensus-service/src/persistence.rs` at 675a9448 (identical
//! at 1e35881 and 2d323a1), copied verbatim. The tree's own versions read the
//! §5.1(b) journal-open marker (a 40-byte vote log) since then; the rollback
//! tests run this copy, and `view_entry_journal.rs` checks its text against
//! the pin's hash.

use super::pin_durable_lock::{durable_lock_path, load_durable_lock};
use n42_consensus_service::persistence::{JournalState, VoteLogRecord};
use std::io::{self, Read};
use std::path::Path;

const VOTE_LOG_FIELD_BYTES: u64 = 8;
const VOTE_LOG_V2_BYTES: u64 = 16;
const VOTE_LOG_V3_BYTES: u64 = 24;
const VOTE_LOG_BYTES: u64 = 32;

pub fn load_vote_log(path: &Path) -> io::Result<VoteLogRecord> {
    match std::fs::File::open(path) {
        Ok(mut f) => {
            let len = f.metadata()?.len();
            if ![
                VOTE_LOG_FIELD_BYTES,
                VOTE_LOG_V2_BYTES,
                VOTE_LOG_V3_BYTES,
                VOTE_LOG_BYTES,
            ]
            .contains(&len)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid vote log length {len}; expected 8, 16, 24 or 32 bytes"),
                ));
            }
            let mut fields = [0u64; 4];
            for field in fields
                .iter_mut()
                .take((len / VOTE_LOG_FIELD_BYTES) as usize)
            {
                let mut bytes = [0u8; 8];
                f.read_exact(&mut bytes)?;
                *field = u64::from_le_bytes(bytes);
            }
            if len == VOTE_LOG_FIELD_BYTES {
                fields[1] = fields[0];
            }
            Ok(VoteLogRecord {
                last_voted_view: fields[0],
                last_commit_voted_view: fields[1],
                last_timeout_view: fields[2],
                vote_floor: fields[3],
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(VoteLogRecord::default()),
        Err(e) => Err(e),
    }
}

pub fn classify_journal(vote_log_path: &Path) -> io::Result<JournalState> {
    let empty_file = std::fs::metadata(vote_log_path).is_ok_and(|meta| meta.len() == 0);
    let record = if empty_file {
        VoteLogRecord::default()
    } else {
        load_vote_log(vote_log_path)?
    };
    let lock = load_durable_lock(vote_log_path)?;
    if !record.is_empty() {
        return Ok(JournalState::Present(record));
    }
    if lock.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "durable lock {} exists but the vote log {} records nothing; the consensus journal is partial (AM43)",
                durable_lock_path(vote_log_path).display(),
                vote_log_path.display()
            ),
        ));
    }
    Ok(JournalState::Missing)
}
