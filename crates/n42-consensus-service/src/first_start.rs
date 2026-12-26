//! A note in the consensus directory of a member: how the directory was first started, and
//! every halt since. Log files are rotated away; this stays.
//!
//! The first start writes it before anything else in the directory, so before the first
//! signature. A directory that was in use before has none and never gets one: nobody knows
//! what happened in it.

use crate::given_floor::{NODE_STATE_NAMES, first_file_of};
use alloy_primitives::{B256, Bytes};
use serde::{Deserialize, Serialize};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

pub const FIRST_START_FILE: &str = "first_start.json";
/// The name without its endings, as [`first_file_of`] compares it.
pub const FIRST_START_NAME: &str = "first_start";
const VERSION: u32 = 1;
/// More halts than this say nothing new.
const HALTS_KEPT: usize = 32;
const TEXT_KEPT: usize = 1024;

/// What the command of the first start said about the key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FirstStart {
    /// Vote floor 0: the key has signed nothing.
    New {},
    Floor {
        floor: u64,
    },
    /// No floor: the member waits.
    NoFloor {},
    /// With the handover file of SHA-256 `file`, from the old directory of this key.
    Handover {
        file: B256,
        floor: u64,
    },
    /// The whole chain starts from the head of an import.
    ChainFromHead {
        number: u64,
        hash: B256,
        floor: u64,
    },
}

impl FirstStart {
    pub fn of(floor: Option<u64>, head: Option<(u64, B256)>) -> Self {
        match (floor, head) {
            (floor, Some((number, hash))) => Self::ChainFromHead {
                number,
                hash,
                floor: floor.unwrap_or(0),
            },
            (Some(0), None) => Self::New {},
            (Some(floor), None) => Self::Floor { floor },
            (None, None) => Self::NoFloor {},
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotedHalt {
    pub at_unix_ms: u64,
    pub what: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub version: u32,
    pub genesis_hash: B256,
    pub public_key: Bytes,
    pub first_start: FirstStart,
    pub at_unix_ms: u64,
    /// The version of the program that wrote the note.
    pub program: String,
    pub halts: Vec<NotedHalt>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    note: Note,
    blake3: B256,
}

fn sum(note: &Note) -> io::Result<B256> {
    let bytes = serde_json::to_vec(note).map_err(io::Error::other)?;
    Ok(B256::from(*blake3::hash(&bytes).as_bytes()))
}

fn damaged(dir: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{} says how this directory was first started, and {what}. {}",
            dir.join(FIRST_START_FILE).display(),
            n42_consensus::NEW_DIRECTORY_HELP
        ),
    )
}

/// The note of `dir`, `None` where there is none. One that is damaged or of another form is
/// an error of the kind `InvalidData`.
pub fn load(dir: &Path) -> io::Result<Option<Note>> {
    let bytes = match std::fs::read(dir.join(FIRST_START_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let stored: Stored = serde_json::from_slice(&bytes)
        .map_err(|error| damaged(dir, &format!("it cannot be read: {error}")))?;
    if stored.note.version != VERSION {
        return Err(damaged(dir, "its version is not known"));
    }
    if stored.blake3 != sum(&stored.note)? {
        return Err(damaged(dir, "its checksum does not fit"));
    }
    Ok(Some(stored.note))
}

fn store(dir: &Path, note: &Note) -> io::Result<()> {
    let stored = Stored {
        blake3: sum(note)?,
        note: note.clone(),
    };
    let path = dir.join(FIRST_START_FILE);
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(&stored).map_err(io::Error::other)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    std::fs::File::open(dir)?.sync_all()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Checks the note of `dir` for this chain and key, or writes it when nothing was started
/// here yet. Call it after the checks of a start and before the first write in `dir`; if it
/// fails, the start must end.
pub fn begin(
    dir: &Path,
    genesis_hash: B256,
    public_key: &[u8],
    first_start: FirstStart,
    program: &str,
) -> io::Result<()> {
    let _one = lock();
    let used = first_file_of(dir, &[NODE_STATE_NAMES])?;
    if let Some(note) = load(dir)? {
        if note.genesis_hash != genesis_hash {
            return Err(damaged(dir, "it is of another chain"));
        }
        if note.public_key[..] != *public_key {
            return Err(damaged(dir, "it is of another key"));
        }
        if !note.halts.is_empty() {
            if used.is_none() {
                return Err(damaged(
                    dir,
                    "it names a halt, and the other files are gone",
                ));
            }
            tracing::warn!(target: "n42::cli", halts = ?note.halts, "{FIRST_START_FILE}: this member has halted before");
        }
        if note.first_start == first_start || begun(dir)? {
            return Ok(());
        }
        // An earlier start ended before it began: this one is the first. Without a floor of
        // its own it goes on with that of the vote log.
        let given = crate::wait_record::load_wait(&dir.join("vote_log.bin"))?
            .map(|wait| wait.given)
            .filter(|given| *given > 0);
        let first_start = match (first_start, given) {
            (FirstStart::NoFloor {}, Some(floor)) => FirstStart::Floor { floor },
            (first_start, _) => first_start,
        };
        let note = Note {
            first_start,
            at_unix_ms: now_ms(),
            program: program.to_owned(),
            ..note
        };
        return store(dir, &note);
    } else if let Some(found) = used {
        tracing::info!(target: "n42::cli", found, "{FIRST_START_FILE}: none here, the directory was in use before; its log files are the only record of its first start and its halts");
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let note = Note {
        version: VERSION,
        genesis_hash,
        public_key: public_key.to_vec().into(),
        first_start,
        at_unix_ms: now_ms(),
        program: program.to_owned(),
        halts: Vec::new(),
    };
    store(dir, &note)?;
    crate::qualification_abort_at("first_start_noted");
    tracing::info!(target: "n42::cli", first_start = ?note.first_start, "{FIRST_START_FILE}: written");
    Ok(())
}

/// Whether a start got beyond its floor in `dir`: not while the floor is still to be held
/// against what is stored, nor where a first write was cut off.
fn begun(dir: &Path) -> io::Result<bool> {
    let wait = crate::wait_record::load_wait(&dir.join("vote_log.bin"))?;
    // One that waits with a handed record has begun: the file is for this directory alone.
    let handed = crate::wait_record::WaitReason::Handed;
    if wait.is_some_and(|wait| wait.unproven && wait.own_view == 0 && wait.reason != handed) {
        return Ok(false);
    }
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        let stem = name.split('.').next().unwrap_or_default();
        if NODE_STATE_NAMES.contains(&stem) && !name.ends_with(".tmp") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    static ONE_WRITER: Mutex<()> = Mutex::new(());
    ONE_WRITER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Adds a halt to the note of `dir`, durably; the same one only once. Call it before the
/// halt's own file is written. A directory without a note stays without, and a damaged one is
/// left as it is: no start takes it.
pub fn add_halt(dir: &Path, what: &str) -> io::Result<()> {
    let _one = lock();
    let mut note = match load(dir) {
        Ok(Some(note)) => note,
        Ok(None) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::error!(target: "n42::cli", %error, what, "a halt is not in the note");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let what: String = what.chars().take(TEXT_KEPT).collect();
    if note.halts.len() >= HALTS_KEPT || note.halts.iter().any(|halt| halt.what == what) {
        return Ok(());
    }
    note.halts.push(NotedHalt {
        at_unix_ms: now_ms(),
        what,
    });
    store(dir, &note)
        .map_err(|error| io::Error::new(error.kind(), format!("{FIRST_START_FILE}: {error}")))?;
    crate::qualification_abort_at("halt_noted");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAIN: B256 = B256::repeat_byte(1);
    const KEY: [u8; 48] = [7; 48];

    fn begin_with(dir: &Path, floor: u64) -> io::Result<()> {
        begin(dir, CHAIN, &KEY, FirstStart::of(Some(floor), None), "test")
    }

    #[test]
    fn the_first_start_is_noted_and_later_ones_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        let path = dir.path().join(FIRST_START_FILE);
        let first = std::fs::read(&path).unwrap();
        // The same command after a stop right behind the note.
        begin_with(dir.path(), 0).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first);
        // Another one: nothing was started with the first.
        begin_with(dir.path(), 8).unwrap();
        let note = load(dir.path()).unwrap().unwrap();
        assert_eq!(note.first_start, FirstStart::Floor { floor: 8 });
        // A first write that was cut off, and a floor not yet held against the store.
        std::fs::write(dir.path().join("vote_log.tmp"), [0; 9]).unwrap();
        begin_with(dir.path(), 0).unwrap();
        let kind = || load(dir.path()).unwrap().unwrap().first_start;
        assert_eq!(kind(), FirstStart::New {});
        let wait = crate::wait_record::WaitRecord {
            given: 8,
            unproven: true,
            ..crate::wait_record::WaitRecord::after(&[0; 32], false)
        };
        std::fs::write(dir.path().join("vote_log.bin"), wait.encode()).unwrap();
        begin_with(dir.path(), 8).unwrap();
        let note = load(dir.path()).unwrap().unwrap();
        assert_eq!(note.first_start, FirstStart::Floor { floor: 8 });
        // Without a floor in the command the one of the vote log goes on.
        begin(dir.path(), CHAIN, &KEY, FirstStart::NoFloor {}, "test").unwrap();
        assert_eq!(kind(), FirstStart::Floor { floor: 8 });
        let head = FirstStart::of(Some(9), Some((1, CHAIN)));
        begin(dir.path(), CHAIN, &KEY, head.clone(), "test").unwrap();
        assert_eq!(kind(), head);
        begin(dir.path(), CHAIN, &KEY, FirstStart::NoFloor {}, "test").unwrap();
        assert_eq!(kind(), FirstStart::Floor { floor: 8 });
        let note = load(dir.path()).unwrap().unwrap();
        // From then on it is as it is.
        std::fs::write(dir.path().join("vote_log.bin"), [0; 40]).unwrap();
        begin_with(dir.path(), 16).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), note);
        assert!(!dir.path().join("first_start.json.tmp").exists());
    }

    #[test]
    fn a_directory_from_before_gets_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vote_log.bin"), [0; 40]).unwrap();
        begin_with(dir.path(), 0).unwrap();
        add_halt(dir.path(), "a halt").unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
    }

    #[test]
    fn a_note_of_another_chain_or_key_or_a_damaged_one_ends_the_start() {
        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        let path = dir.path().join(FIRST_START_FILE);
        let good = std::fs::read_to_string(&path).unwrap();
        let refused = |chain, key: [u8; 48]| {
            let error = begin(dir.path(), chain, &key, FirstStart::New {}, "test").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            error.to_string()
        };
        assert!(refused(B256::ZERO, KEY).contains("another chain"));
        assert!(refused(CHAIN, [8; 48]).contains("another key"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), good);
        for (bad, why) in [
            (
                good.replace("\"program\": \"test\"", "\"program\": \"x\""),
                "checksum",
            ),
            (good.replace("\"version\": 1", "\"version\": 2"), "version"),
            (good[..good.len() / 2].to_owned(), "cannot be read"),
            (String::new(), "cannot be read"),
        ] {
            assert_ne!(bad, good);
            std::fs::write(&path, &bad).unwrap();
            assert!(refused(CHAIN, KEY).contains(why), "{why}");
            // A halt goes on all the same, and nothing is made good.
            add_halt(dir.path(), "a halt").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    /// Each kind of halt is in the note, and its own file is written also when the note
    /// cannot be.
    #[test]
    fn every_halt_is_noted() {
        use crate::halt::{HALT_FILE, Halt, HaltEvidence, HaltReason};
        use n42_consensus::VoteLogWriter as _;
        let evidence = || HaltEvidence {
            reason: HaltReason::Unreadable {
                error: "a test".to_owned(),
            },
            view: 9,
            commit_qc: None,
            at_unix_ms: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        Halt::open(dir.path()).unwrap().trip(evidence());
        // A start that finds it adds nothing.
        assert!(Halt::open(dir.path()).unwrap().is_halted());
        let log = crate::persistence::FileVoteLog::open(dir.path().join("vote_log.bin")).unwrap();
        log.record_restore_corruption(31, "a test").unwrap();
        let halts = load(dir.path()).unwrap().unwrap().halts;
        assert_eq!(halts.len(), 2, "{halts:?}");
        assert!(halts[0].what.starts_with("halt at view 9: "));
        assert!(
            halts[1]
                .what
                .starts_with("restore corruption, certificate of view 31: ")
        );
        // A start that finds the files adds what the note doesn't have yet.
        let path = dir.path().join(FIRST_START_FILE);
        let silent = Note {
            halts: Vec::new(),
            ..load(dir.path()).unwrap().unwrap()
        };
        store(dir.path(), &silent).unwrap();
        assert!(Halt::open(dir.path()).unwrap().is_halted() && path.exists());
        let log = dir.path().join("vote_log.bin");
        crate::persistence::refuse_restore_corruption_marker(&log).unwrap_err();
        assert_eq!(load(dir.path()).unwrap().unwrap().halts.len(), 2);

        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        let blocker = dir.path().join("first_start.json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        let halt = Halt::open(dir.path()).unwrap();
        halt.trip(evidence());
        assert!(halt.is_unwritten() && dir.path().join(HALT_FILE).exists());
        std::fs::remove_dir(&blocker).unwrap();
        assert!(halt.ensure_written());
        assert_eq!(load(dir.path()).unwrap().unwrap().halts.len(), 1);
    }

    #[test]
    fn halts_are_added_once_and_stay() {
        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        for what in ["one", "two", "one"] {
            add_halt(dir.path(), what).unwrap();
        }
        // The other files are gone: not a new directory.
        for floor in [0, 8] {
            let error = begin_with(dir.path(), floor).unwrap_err();
            assert!(error.to_string().contains("names a halt"), "{error}");
        }
        std::fs::write(dir.path().join("vote_log.bin"), [0; 40]).unwrap();
        begin_with(dir.path(), 0).unwrap();
        let halts = load(dir.path()).unwrap().unwrap().halts;
        let whats: Vec<_> = halts.iter().map(|halt| halt.what.as_str()).collect();
        assert_eq!(whats, ["one", "two"]);
        for n in 0..HALTS_KEPT {
            add_halt(dir.path(), &format!("{n}{}", "x".repeat(2 * TEXT_KEPT))).unwrap();
        }
        assert_eq!(load(dir.path()).unwrap().unwrap().halts.len(), HALTS_KEPT);
        // It cannot be written: the caller hears of it.
        let dir = tempfile::tempdir().unwrap();
        begin_with(dir.path(), 0).unwrap();
        std::fs::create_dir(dir.path().join("first_start.json.tmp")).unwrap();
        assert!(add_halt(dir.path(), "three").is_err());
    }
}
