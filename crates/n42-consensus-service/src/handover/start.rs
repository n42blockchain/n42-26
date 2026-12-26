//! The start of a member in a new directory with the handover file of its old one.
//!
//! [`check`] reads only. [`Taking::begin`] then writes, each step synced before the next:
//!
//! 1. the note of the first start ([`crate::first_start`]), and [`START_FILE`] in the new directory: the file's SHA-256, a random token, the lock, the
//!    highest view signed;
//! 2. the note of use in the retired directory: from here on the file is for this one alone;
//! 3. the lock, as this member's durable lock;
//! 4. the vote log: this member waits, with the floor of the command, for the block of that
//!    lock. It names the reason, and [`START_FILE`] the lock, so the floor never stands
//!    without the lock ([`check_lock`]).
//!
//! Nothing is signed before the wait ends. The blocks of the file go into the block journal
//! ([`Taking::journal_blocks`]) and through the import like every journalled block.

use super::seal::{Used, check_sealed, read_used, write_used};
use super::{Handover, HandoverError, Member, Verified};
use crate::block_journal::{BlockJournal, Durability};
use crate::first_start::{self, FirstStart};
use crate::given_floor::NODE_STATE_NAMES;
use crate::persistence::{self as p, JournalState};
use crate::view_entry::{JournalFile, JournalIo as _, OsJournalIo};
use crate::wait_record::{WaitReason, WaitRecord, load_wait};
use alloy_primitives::B256;
use n42_primitives::consensus::QuorumCertificate;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// In the new directory: which file it was begun with.
pub const START_FILE: &str = "handover_start.bin";
const START_TAG: &[u8; 8] = b"N42HNEW1";
const START_BYTES: usize = 8 + 32 + 32 + 8 + 32 + 8;

#[derive(Debug)]
pub struct Request<'a> {
    /// The directory of the handover file.
    pub file: &'a Path,
    /// The consensus directory that gave it.
    pub sealed: &'a Path,
    /// The new consensus directory.
    pub dir: &'a Path,
    pub member: &'a Member,
    /// The operator's vote floor.
    pub floor: u64,
}

/// What a start with a handover file is.
#[derive(Debug)]
pub enum Plan {
    /// The first start of the new directory, or one more before the wait has ended.
    Take(Box<Taking>),
    /// The member's own record covers the file; the text is for the operator.
    LeftOut(String),
}

/// The content of [`START_FILE`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Begun {
    pub file: B256,
    pub token: B256,
    pub lock_view: u64,
    pub lock_hash: B256,
    /// The highest view that the file knows as signed.
    pub signed_up_to: u64,
}

#[derive(Debug)]
pub struct Taking {
    handover: Handover,
    pub verified: Verified,
    genesis_hash: B256,
    /// Of the member.
    key: Vec<u8>,
    dir: PathBuf,
    sealed: PathBuf,
    pub floor: u64,
    begun: Begun,
    /// [`START_FILE`] is there.
    marked: bool,
    /// The note of use is there.
    noted: bool,
}

fn refuse<T>(what: impl Into<String>) -> Result<T, HandoverError> {
    Err(HandoverError::Start(what.into()))
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> HandoverError + '_ {
    move |source| HandoverError::Io {
        path: path.to_owned(),
        source,
    }
}

fn vote_log(dir: &Path) -> PathBuf {
    dir.join("vote_log.bin")
}

/// Reads [`START_FILE`]; `None` where no handover was begun. Damage is an error.
pub fn read_begun(dir: &Path) -> io::Result<Option<Begun>> {
    let path = dir.join(START_FILE);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let whole = raw.len() == START_BYTES + 32
        && raw[..8] == *START_TAG
        && raw[START_BYTES..] == blake3::hash(&raw[..START_BYTES]).as_bytes()[..];
    if !whole {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is damaged; it says which handover file this directory was begun with",
                path.display()
            ),
        ));
    }
    let mut view = [0; 8];
    view.copy_from_slice(&raw[72..80]);
    let mut signed = [0; 8];
    signed.copy_from_slice(&raw[112..120]);
    Ok(Some(Begun {
        file: B256::from_slice(&raw[8..40]),
        token: B256::from_slice(&raw[40..72]),
        lock_view: u64::from_le_bytes(view),
        lock_hash: B256::from_slice(&raw[80..112]),
        signed_up_to: u64::from_le_bytes(signed),
    }))
}

fn write_begun(dir: &Path, begun: &Begun) -> io::Result<()> {
    let mut raw = START_TAG.to_vec();
    raw.extend_from_slice(begun.file.as_slice());
    raw.extend_from_slice(begun.token.as_slice());
    raw.extend_from_slice(&begun.lock_view.to_le_bytes());
    raw.extend_from_slice(begun.lock_hash.as_slice());
    raw.extend_from_slice(&begun.signed_up_to.to_le_bytes());
    let sum = blake3::hash(&raw);
    raw.extend_from_slice(sum.as_bytes());
    let path = dir.join(START_FILE);
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&raw)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    n42_jmt::snapshot::sync_parent_directory(&path)
}

#[cfg(test)]
pub(crate) fn write_begun_for_test(dir: &Path, signed: u64, lock_view: u64, lock_hash: B256) {
    let begun = Begun {
        file: B256::ZERO,
        token: B256::ZERO,
        lock_view,
        lock_hash,
        signed_up_to: signed,
    };
    write_begun(dir, &begun).unwrap();
}

fn covers(lock: Option<&QuorumCertificate>, view: u64, hash: B256) -> bool {
    lock.is_some_and(|lock| lock.view > view || (lock.view, lock.block_hash) == (view, hash))
}

/// Refuses a member that waits with a handed lock whose lock is gone or lower. Every start
/// asks; reads only.
pub fn check_lock(vote_log_path: &Path) -> io::Result<()> {
    if load_wait(vote_log_path)?.is_none_or(|wait| wait.reason != WaitReason::Handed) {
        return Ok(());
    }
    let dir = vote_log_path.parent().unwrap_or(Path::new("."));
    let lock = p::load_durable_lock(vote_log_path)?;
    let begun = read_begun(dir)?;
    if begun.is_some_and(|begun| covers(lock.as_ref(), begun.lock_view, begun.lock_hash)) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "this member waits with the lock of a handover file, and {} or the lock is not there or is another: its record counts as lost. Keep the directory as it is and report it",
            START_FILE
        ),
    ))
}

/// Refuses a start without the handover file in a directory that a start with one has begun
/// and that has no vote log yet: only the same command goes on there. Reads only.
pub fn refuse_half_begun(vote_log_path: &Path) -> io::Result<()> {
    let dir = vote_log_path.parent().unwrap_or(Path::new("."));
    if vote_log_path.try_exists()? || read_begun(dir)?.is_none() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "a start with a handover file was cut off in this directory: give the same command, with the handover file, again",
    ))
}

/// Every check of a start with a handover file.
pub fn check(request: &Request<'_>) -> Result<Plan, HandoverError> {
    let Request {
        file,
        sealed,
        dir,
        member,
        floor,
    } = *request;
    if !member.profile1 {
        return refuse("it is for a validator of a Profile-1 chain");
    }
    let real = |path: &Path| path.canonicalize().map_err(at(path));
    if dir.exists() {
        let here = real(dir)?;
        if real(file)?.starts_with(&here) || real(sealed)?.starts_with(&here) {
            return refuse(
                "the handover file and the retired directory have to lie outside the new one",
            );
        }
    }
    let handover = Handover::read(file)?;
    let verified = handover.verify(member)?;
    verified.check_floor(member, floor)?;
    let (view, hash) = (verified.lock.view, verified.lock.block_hash);

    let log = vote_log(dir);
    let wait = load_wait(&log).map_err(at(&log))?;
    let begun = read_begun(dir).map_err(at(dir))?;
    let ours = begun.is_some_and(|begun| begun.file == handover.sha256);
    let lock = p::load_durable_lock(&log).map_err(at(dir))?;
    match wait {
        Some(wait) if wait.reason == WaitReason::Handed => {
            check_lock(&log).map_err(at(dir))?;
            if !ours {
                return refuse("this directory was started with another handover file");
            }
            if floor < wait.given {
                return refuse(format!(
                    "vote floor {floor} is below {}, with which this directory was started with the same file",
                    wait.given
                ));
            }
        }
        Some(wait) => {
            // Its key was heard here above all that the file names, or its record is lost.
            if !(ours && wait.reason == WaitReason::OwnMessage && wait.given >= view) {
                return refuse(
                    "this directory has a vote record of its own, which waits. The file is for a new directory",
                );
            }
            return Ok(Plan::LeftOut(format!(
                "the handover file is left out: this member waits for a commit above view {}, in which its key was heard; take the file out of the command",
                wait.given.max(wait.own_view)
            )));
        }
        None => {
            let journal = p::classify_journal(&log);
            if log.exists()
                && let JournalState::Present(record) = journal.map_err(at(&log))?
            {
                let passed = record
                    .vote_floor
                    .max(record.last_voted_view)
                    .max(record.last_commit_voted_view)
                    .max(record.last_timeout_view);
                if passed < floor || !covers(lock.as_ref(), view, hash) {
                    let held = lock.map_or(0, |lock| lock.view);
                    return refuse(format!(
                        "this directory has a vote record of its own, up to view {passed} with a lock of view {held}. It does not cover the file: floor {floor}, lock of view {view}. The key may have signed elsewhere since; this record counts as lost. Do not start the directory again, keep it as it is and report it"
                    ));
                }
                return Ok(Plan::LeftOut(format!(
                    "the handover file is left out: this member's own record has passed view {passed} and covers it; take the file out of the command"
                )));
            }
            if begun.is_some() && !ours {
                return refuse("this directory was begun with another handover file");
            }
            refuse_used(dir, ours, ours && covers(lock.as_ref(), view, hash))?;
        }
    }
    let key = match member.validators.get_public_key(member.index) {
        Ok(key) => key.to_bytes().to_vec(),
        Err(error) => return refuse(error.to_string()),
    };
    check_sealed(sealed, &handover.file, handover.sha256)?;
    let used = read_used(sealed)?;
    let taken = begun.map(|begun| Used {
        file: begun.file,
        token: begun.token,
    });
    if used.is_some() && used != taken {
        return refuse(
            "the retired directory says that a start has taken its file, and it was not this directory, or this one was made anew. The file is dead: what the key signed with it is not known here. The member goes the way of a lost vote record",
        );
    }
    if used.is_none() && wait.is_some() {
        return refuse(
            "this directory has taken the file, and the retired one does not say so: it is not the one that gave it",
        );
    }
    Ok(Plan::Take(Box::new(Taking {
        begun: begun.unwrap_or_else(|| Begun {
            file: handover.sha256,
            token: B256::from(rand::random::<[u8; 32]>()),
            lock_view: view,
            lock_hash: hash,
            signed_up_to: verified.signed_up_to,
        }),
        marked: begun.is_some(),
        noted: used.is_some(),
        dir: dir.to_owned(),
        sealed: sealed.canonicalize().map_err(at(sealed))?,
        floor,
        genesis_hash: member.genesis_hash,
        key,
        handover,
        verified,
    })))
}

/// A new directory, or the unused output of an import, holds nothing that a node writes.
/// `begun` and `lock_written`: but for what a start with the file wrote before it stopped.
/// Nothing is ever read from the part of a file that was cut off.
fn refuse_used(dir: &Path, begun: bool, lock_written: bool) -> Result<(), HandoverError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(at(dir)(error)),
    };
    for entry in entries {
        let name = entry.map_err(at(dir))?.file_name();
        let name = name.to_string_lossy();
        let stem = name.split('.').next().unwrap_or_default();
        let ours = begun && (stem == "handover_start" || name.ends_with(".tmp"))
            || name == "handover_start.tmp"
            || lock_written && stem == "locked_qc";
        if NODE_STATE_NAMES.contains(&stem) && !ours {
            return refuse(format!(
                "{} was in use before ({name} is there). The file is for a new directory",
                dir.display()
            ));
        }
    }
    Ok(())
}

impl Taking {
    /// Takes the file for this directory, see the module text. The same start again goes on
    /// where it stopped.
    pub fn begin(&self) -> Result<(), HandoverError> {
        self.begin_with(&|_| Ok(()))
    }

    pub(super) fn begin_with(
        &self,
        step: &dyn Fn(&str) -> Result<(), HandoverError>,
    ) -> Result<(), HandoverError> {
        let dir = self.dir.as_path();
        // No process is at work in the retired directory, nor a second start with the file.
        let _held = crate::dir_lock::take(&self.sealed).map_err(at(&self.sealed))?;
        let begun = &self.begun;
        std::fs::create_dir_all(dir).map_err(at(dir))?;
        let voided = crate::void_views::VOID_VIEWS_FILE;
        if (self.handover.file.records.iter()).any(|r| r.name == voided && r.len.is_some()) {
            tracing::warn!(target: "n42::cli", "the old directory has {voided}, which the handover file does not carry: give the same --consensus.void-views here");
        }
        step("noted")?;
        let first = FirstStart::Handover {
            file: begun.file,
            floor: self.floor,
        };
        let program = env!("CARGO_PKG_VERSION");
        first_start::begin(dir, self.genesis_hash, &self.key, first, program).map_err(at(dir))?;
        step("token")?;
        if self.marked {
            n42_jmt::snapshot::sync_parent_directory(&dir.join(START_FILE)).map_err(at(dir))?;
        } else {
            write_begun(dir, begun).map_err(at(dir))?;
        }
        step("note")?;
        let used = Used {
            file: begun.file,
            token: begun.token,
        };
        match read_used(&self.sealed)? {
            None if self.noted => {
                return refuse("the note of use is gone from the retired directory");
            }
            None => write_used(&self.sealed, used)?,
            Some(there) if there == used => {
                let path = self.sealed.join(super::seal::USED_FILE);
                n42_jmt::snapshot::sync_parent_directory(&path).map_err(at(&self.sealed))?;
            }
            Some(_) => return refuse("another start has just taken the file"),
        }
        step("lock")?;
        let log = vote_log(dir);
        let held = p::load_durable_lock(&log).map_err(at(dir))?;
        if !covers(held.as_ref(), begun.lock_view, begun.lock_hash) {
            p::write_durable_lock(&log, &self.verified.lock).map_err(at(dir))?;
        }
        step("log")?;
        let wait = load_wait(&log).map_err(at(&log))?;
        let record = WaitRecord {
            reason: WaitReason::Handed,
            given: self.floor,
            // A floor held against what is stored here stays so when it is raised.
            unproven: wait.is_none_or(|wait| wait.unproven),
            ..wait.unwrap_or_else(|| WaitRecord::after(&[0; 32], false))
        };
        if wait.is_none_or(|wait| wait.given < self.floor) {
            p::replace_vote_log(&OsJournalIo, &log, &record.encode()).map_err(at(&log))?;
        }
        OsJournalIo
            .sync_dir(JournalFile::VoteLog, &log)
            .map_err(at(&log))?;
        step("end")
    }

    /// Puts the blocks of the file into the journal, whose replay imports them. Nothing is
    /// written when the block below them is not persisted here: then the member asks its
    /// peers. Returns whether they are there.
    pub fn journal_blocks(
        &self,
        member: &Member,
        journal: &BlockJournal,
    ) -> Result<bool, HandoverError> {
        let lock = self.verified.lock.block_hash;
        for entry in &self.verified.blocks {
            let handed = self.handover.block(member, entry)?;
            let refuse = |reason: String| HandoverError::Block {
                hash: entry.hash,
                reason,
            };
            let block = n42_network::decode_profile1_block_rlp(&handed.rlp)
                .map_err(|error| refuse(error.to_string()))?;
            let execution = crate::replay_import::build_gov5_gossip_execution_data(&block)
                .map_err(|error| refuse(error.to_string()))?;
            journal.note_lineage(handed.hash, handed.parent, handed.number);
            journal.stage_execution(handed.hash, handed.view, block.header.timestamp, &execution);
        }
        if self.verified.blocks.is_empty() {
            return Ok(journal.is_durable_or_persisted(lock));
        }
        let written = journal.ensure_durable(lock).map_err(at(journal.path()))?;
        Ok(matches!(written, Durability::Durable(_)))
    }
}
