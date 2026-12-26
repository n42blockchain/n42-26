//! What `vote_log.bin` holds while a member waits, and what is written about the floor
//! that ends the wait.
//!
//! A member whose vote record is lost signs nothing until its wait ends. Its vote log has
//! the long form then, [`WaitRecord`]: longer than a log that votes go into, and written
//! as a whole. It tells a GIVEN floor from the [`WaitRecord::least`] value of a floor that
//! is yet to be collected: no commit ends a wait by the second one.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The length of the long form.
pub(crate) const WAIT_BYTES: usize = 104;
/// The views signed in come first, as in every other vote log.
const FLOOR: std::ops::Range<usize> = 24..32;
const MARK: std::ops::Range<usize> = 32..40;
const WAIT_MARK: &[u8; 8] = b"N42WAIT1";
const VERSION: u16 = 1;
const SUM: std::ops::Range<usize> = 72..WAIT_BYTES;
const BARRED: u8 = 1;
const NEW_KEY: u8 = 2;
const COLLECTED: u8 = 4;
const UNPROVEN: u8 = 8;

/// Why a member waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WaitReason {
    /// The vote record is gone.
    Lost = 1,
    /// The record shows no signature of this key.
    NoSignature = 2,
    /// A message of this key came that the record does not know.
    OwnMessage = 3,
    /// The record was handed on by another directory of this key; the member waits for the
    /// block of the lock that came with it.
    Handed = 4,
}

/// The vote log of a member that waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitRecord {
    /// The views signed in, as the log held them before.
    pub last_voted_view: u64,
    pub last_commit_voted_view: u64,
    pub last_timeout_view: u64,
    pub reason: WaitReason,
    /// A message was lost before it was checked.
    pub barred: bool,
    /// The log said that the key starts new.
    pub new_key: bool,
    /// [`Self::least`] is a floor collected from view reports, or lies above one.
    pub collected: bool,
    /// The given floor was not yet held against what is stored here.
    pub unproven: bool,
    /// The floor that was given, 0 for none. Only this one lasts over a restart.
    pub given: u64,
    /// No floor lies below: earlier floors, the views known here, a floor collected
    /// before a stop.
    pub least: u64,
    /// The highest message of this key that asks for a commit above it, 0 for none.
    pub own_view: u64,
    /// How often this key was heard elsewhere.
    pub count: u32,
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the vote log says that this member waits, and {what}; refusing to guess. {}",
            n42_consensus::NEW_DIRECTORY_HELP
        ),
    )
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut field = [0; 8];
    field.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(field)
}

impl WaitRecord {
    /// The beginning of a wait: what the vote log held before, as the four fields of
    /// `log`. No later floor lies below its floor, nor below a view signed in.
    pub(crate) fn after(log: &[u8], new_key: bool) -> Self {
        let [voted, committed, timeout, floor] = [0, 8, 16, 24].map(|at| u64_at(log, at));
        let floor = match floor {
            n42_consensus::VOTE_FLOOR_UNKNOWN => 0,
            floor => floor,
        };
        let signed = voted.max(committed).max(timeout);
        Self {
            last_voted_view: voted,
            last_commit_voted_view: committed,
            last_timeout_view: timeout,
            reason: match signed == 0 && floor > 0 {
                true => WaitReason::NoSignature,
                false => WaitReason::Lost,
            },
            barred: false,
            new_key,
            collected: false,
            unproven: false,
            given: 0,
            least: floor.max(signed),
            own_view: 0,
            count: 0,
        }
    }

    pub(crate) fn encode(&self) -> [u8; WAIT_BYTES] {
        let mut bytes = [0; WAIT_BYTES];
        for (at, field) in [
            (0, self.last_voted_view),
            (8, self.last_commit_voted_view),
            (16, self.last_timeout_view),
            // No reader of the first four fields finds a floor here.
            (FLOOR.start, n42_consensus::VOTE_FLOOR_UNKNOWN),
            (44, self.given),
            (52, self.least),
            (60, self.own_view),
        ] {
            bytes[at..at + 8].copy_from_slice(&field.to_le_bytes());
        }
        bytes[MARK].copy_from_slice(WAIT_MARK);
        bytes[40..42].copy_from_slice(&VERSION.to_le_bytes());
        bytes[42] = self.reason as u8;
        bytes[43] = u8::from(self.barred) * BARRED
            + u8::from(self.new_key) * NEW_KEY
            + u8::from(self.collected) * COLLECTED
            + u8::from(self.unproven) * UNPROVEN;
        bytes[68..72].copy_from_slice(&self.count.to_le_bytes());
        let sum = blake3::hash(&bytes[..SUM.start]);
        bytes[SUM].copy_from_slice(sum.as_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != WAIT_BYTES {
            return Err(damaged("its length is wrong"));
        }
        if &bytes[MARK] != WAIT_MARK {
            return Err(damaged("its marker is not known"));
        }
        if bytes[SUM] != blake3::hash(&bytes[..SUM.start]).as_bytes()[..] {
            return Err(damaged("its checksum does not fit"));
        }
        if bytes[40..42] != VERSION.to_le_bytes() {
            return Err(damaged("its version is not known"));
        }
        let reason = match bytes[42] {
            1 => WaitReason::Lost,
            2 => WaitReason::NoSignature,
            3 => WaitReason::OwnMessage,
            4 => WaitReason::Handed,
            _ => return Err(damaged("its reason is not known")),
        };
        if u64_at(bytes, FLOOR.start) != n42_consensus::VOTE_FLOOR_UNKNOWN
            || bytes[43] & !(BARRED | NEW_KEY | COLLECTED | UNPROVEN) != 0
        {
            return Err(damaged("a field has a value that is not known"));
        }
        let mut count = [0; 4];
        count.copy_from_slice(&bytes[68..72]);
        Ok(Self {
            last_voted_view: u64_at(bytes, 0),
            last_commit_voted_view: u64_at(bytes, 8),
            last_timeout_view: u64_at(bytes, 16),
            reason,
            barred: bytes[43] & BARRED != 0,
            new_key: bytes[43] & NEW_KEY != 0,
            collected: bytes[43] & COLLECTED != 0,
            unproven: bytes[43] & UNPROVEN != 0,
            given: u64_at(bytes, 44),
            least: u64_at(bytes, 52),
            own_view: u64_at(bytes, 60),
            count: u32::from_le_bytes(count),
        })
    }
}

/// The wait that the vote log at `path` says, `None` when it says none.
pub fn load_wait(path: &Path) -> io::Result<Option<WaitRecord>> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() == WAIT_BYTES => WaitRecord::decode(&bytes).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Beside the vote log: the floor that ended a wait, and the lock it ended with. Written
/// before the end, so a floor in the log is explained by it. While the log says that the
/// member waits it says nothing.
pub const SIGNER_STATE_FILE: &str = "signer_state.bin";
const SIGNER_TAG: &[u8; 8] = b"N42SIGN1";
const SIGNER_BYTES: usize = 8 + 8 + 8 + 32 + 8 + 4 + 1;

/// The content of [`SIGNER_STATE_FILE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignerState {
    /// The floor that ended the wait.
    pub floor: u64,
    /// The lock then: the CommitQC above the floor.
    pub lock_view: u64,
    pub lock_hash: alloy_primitives::B256,
    /// A message of this key at or below this view is from before.
    pub base: u64,
    /// How often this key was heard elsewhere.
    pub count: u32,
    /// The floor came from view reports: it may lie below an old signature.
    pub collected: bool,
}

pub fn signer_state_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name(SIGNER_STATE_FILE)
}

/// Reads [`SIGNER_STATE_FILE`]; `None` when no wait ended here. Damage is an error.
pub fn load_signer_state(vote_log_path: &Path) -> io::Result<Option<SignerState>> {
    let path = signer_state_path(vote_log_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let whole = bytes.len() == SIGNER_BYTES + 32
        && bytes[..8] == SIGNER_TAG[..]
        && bytes[SIGNER_BYTES - 1] <= 1
        && bytes[SIGNER_BYTES..] == blake3::hash(&bytes[..SIGNER_BYTES]).as_bytes()[..];
    if !whole {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is damaged; it says how a wait of this member ended. {}",
                path.display(),
                n42_consensus::NEW_DIRECTORY_HELP
            ),
        ));
    }
    let mut count = [0; 4];
    count.copy_from_slice(&bytes[64..68]);
    Ok(Some(SignerState {
        floor: u64_at(&bytes, 8),
        lock_view: u64_at(&bytes, 16),
        lock_hash: alloy_primitives::B256::from_slice(&bytes[24..56]),
        base: u64_at(&bytes, 56),
        count: u32::from_le_bytes(count),
        collected: bytes[SIGNER_BYTES - 1] == 1,
    }))
}

/// Writes [`SIGNER_STATE_FILE`] durably, as a whole.
pub(crate) fn store_signer_state(vote_log_path: &Path, state: &SignerState) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(SIGNER_BYTES + 32);
    bytes.extend_from_slice(SIGNER_TAG);
    bytes.extend_from_slice(&state.floor.to_le_bytes());
    bytes.extend_from_slice(&state.lock_view.to_le_bytes());
    bytes.extend_from_slice(state.lock_hash.as_slice());
    bytes.extend_from_slice(&state.base.to_le_bytes());
    bytes.extend_from_slice(&state.count.to_le_bytes());
    bytes.push(u8::from(state.collected));
    let sum = blake3::hash(&bytes);
    bytes.extend_from_slice(sum.as_bytes());
    let path = signer_state_path(vote_log_path);
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    crate::qualification_abort_at("signer_state_written");
    std::fs::rename(&tmp, &path)?;
    n42_jmt::snapshot::sync_parent_directory(&path)?;
    crate::qualification_abort_at("signer_state_persisted");
    Ok(())
}
