//! Where a floor from the operator is taken, for a member of a set with others.
//!
//! A floor above 0 lets nobody sign: the member waits with it until a commit above it is
//! here. It is taken in a directory that no node has used, and where the log says that the
//! member waits: with a floor that was given before, or with one collected from view
//! reports. A lost record takes none: nothing here can check the floor against what the key
//! signed, so the way back is a new directory. A record with a signature, or with the
//! marker of a new key, goes on as it is; the floor binds there.
//!
//! When the whole chain starts from one bundle with one floor, nobody could make that
//! commit. The command then names the head of the bundle ([`FIRST_START_FLAG`]), and the
//! member signs above the floor at once.

use crate::persistence::{self as p, JournalState};
use crate::view_entry::{JournalFile, JournalIo, OsJournalIo};
use crate::wait_record::{WaitReason, WaitRecord, load_wait};
use alloy_primitives::B256;
use n42_consensus::{NEW_DIRECTORY_HELP, START_OVER_HELP};
use std::io;
use std::path::Path;

/// `--consensus.floor-from-reports`: this start may collect a floor from view reports.
pub const FLOOR_FROM_REPORTS_FLAG: &str = "--consensus.floor-from-reports";

static FLOOR_FROM_REPORTS: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Takes [`FLOOR_FROM_REPORTS_FLAG`] out of the command line.
pub fn take_floor_from_reports_flag(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> (Vec<std::ffi::OsString>, bool) {
    let args: Vec<_> = args.into_iter().collect();
    let before = args.len();
    let rest: Vec<_> = args
        .into_iter()
        .filter(|arg| arg != FLOOR_FROM_REPORTS_FLAG)
        .collect();
    let given = rest.len() < before;
    (rest, given)
}

/// `--consensus.first-start-head NUMBER:HASH`: the chain starts from an import, and this is
/// the block that the CommitQC names on which the member is locked at the start. With a
/// bundle that is the block after the import's head.
pub const FIRST_START_FLAG: &str = "--consensus.first-start-head";

static FIRST_START: std::sync::OnceLock<(u64, B256)> = std::sync::OnceLock::new();

/// The number and the hash of a block.
type NamedHead = (u64, B256);

/// Takes [`FIRST_START_FLAG`] and its value out of the command line.
pub fn take_first_start_flag(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<(Vec<std::ffi::OsString>, Option<NamedHead>)> {
    let invalid = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{FIRST_START_FLAG} {what}: it needs the head of the import, NUMBER:HASH"),
        )
    };
    let (mut rest, mut head) = (Vec::new(), None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let after = arg
            .to_str()
            .and_then(|arg| arg.strip_prefix(FIRST_START_FLAG));
        let value = match after {
            Some("") => args.next().and_then(|value| value.into_string().ok()),
            Some(value) if value.starts_with('=') => Some(value[1..].to_owned()),
            _ => {
                rest.push(arg);
                continue;
            }
        };
        let value = value.ok_or_else(|| invalid("has no value"))?;
        let named = value
            .split_once(':')
            .and_then(|(number, hash)| Some((number.parse().ok()?, hash.parse().ok()?)))
            .ok_or_else(|| invalid(&format!("{value:?} is no head")))?;
        if head.replace(named).is_some() {
            return Err(invalid("is there twice"));
        }
    }
    Ok((rest, head))
}

/// The head that this command names. Called once, before the node starts.
pub fn set_first_start_head(head: (u64, B256)) {
    let _ = FIRST_START.set(head);
}

pub fn first_start_head() -> Option<(u64, B256)> {
    FIRST_START.get().copied()
}

/// The command of this start has the flag. Called once, before the node starts.
pub fn allow_floor_from_reports() {
    let _ = FLOOR_FROM_REPORTS.set(());
}

pub fn floor_from_reports_allowed() -> bool {
    FLOOR_FROM_REPORTS.get().is_some()
}

/// What a node writes into its data directory, by the name up to the first dot: the
/// temporary files of these and the copies moved aside carry it too. A lock, a certificate
/// or a fork's evidence left there would be taken for the new node's own.
pub const NODE_STATE_NAMES: &[&str] = &[
    // What the key signed, and the certificates behind it.
    "vote_log",
    "vote_record_loss",
    "vote_floor_request",
    "signer_state",
    // The key signs from another directory.
    p::RETIRED_FILE,
    "handover_start",
    "locked_qc",
    "view_entry",
    "timeout_count",
    "committed_head",
    "waiting_commits",
    "void_views",
    "consensus_state",
    // Halts and evidence.
    "profile1_halt",
    "profile1_halt_final",
    "fork-evidence",
    "am50_restore_corruption",
    "equivocations",
    "evidence",
    // Blocks and state.
    "blocks",
    "staking_state",
    "attestation_store",
    "certs",
    "sbmt",
    "twig",
];

/// More of them: what an import from a bundle leaves for the first start, too. The QMDB
/// checkpoint, its base, WAL and replay files, headers and state.
pub const IMPORTED_NAMES: &[&str] = &[
    "gov5_qmdb_branches",
    "native_headers",
    "executed_fields",
    "gov5-bootstrap",
    "gov5-bootstrap-receipt",
    "cp1-anchor",
    "cp1-next-block",
];

/// The first file of `dir` whose name up to the first dot is one of `names`. A directory
/// that is not there holds none.
pub fn first_file_of(dir: &Path, names: &[&[&str]]) -> io::Result<Option<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        let stem = name.split('.').next().unwrap_or_default();
        if names.iter().any(|names| names.contains(&stem)) {
            return Ok(Some(name.into_owned()));
        }
    }
    Ok(None)
}

fn refused(what: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{what}. {NEW_DIRECTORY_HELP}"),
    )
}

/// What the operator's floor makes of a start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GivenFloor {
    /// The member waits. Its floor is in the vote log, or [`Self::record`] writes it; the
    /// rest of the start goes on as without one in the command.
    pub waits: bool,
    /// The whole chain starts from the named head: once the floor is held against what is
    /// stored, [`p::FileVoteLog::begin_first_start`] ends the wait.
    pub first_start: bool,
    write: Option<WaitRecord>,
}

impl GivenFloor {
    /// The floor of the command for the rest of the start.
    pub fn beside(&self, operator_floor: Option<u64>) -> Option<u64> {
        operator_floor.filter(|_| !self.waits)
    }

    /// The first write of the start: the log says that the member waits with the floor.
    pub fn record(&self, vote_log_path: &Path) -> io::Result<()> {
        match &self.write {
            Some(wait) => write_whole(&OsJournalIo, vote_log_path, wait),
            None => Ok(()),
        }
    }
}

/// Decides about the operator's floor of a start of a member that can wait. `journal` is
/// what the vote log holds. Reads only.
///
/// `first_start` is `None` without [`FIRST_START_FLAG`]; otherwise the least floor that
/// the import allows, or why its head is not the named one. The flag counts in a directory
/// that holds nothing but the import, and once more after a stop before the floor was held
/// against what is stored. A member with a record of any other kind leaves it out.
pub fn given_floor_of_a_start(
    vote_log_path: &Path,
    journal: JournalState,
    operator_floor: Option<u64>,
    first_start: Option<Result<u64, String>>,
) -> io::Result<GivenFloor> {
    let decided = decide(vote_log_path, journal, operator_floor)?;
    let Some(import) = first_start else {
        return Ok(decided);
    };
    let begun = match decided.write {
        Some(wait) => Some(wait),
        None => load_wait(vote_log_path)?,
    }
    .is_some_and(|wait| {
        wait.unproven && wait.own_view == 0 && wait.reason != WaitReason::Handed
    });
    let new = matches!(journal, JournalState::Missing) && !vote_log_path.try_exists()?;
    if !begun && !new {
        tracing::warn!(target: "n42::cl::vote_log", "{FIRST_START_FLAG} is left out: this directory has a vote record of its own; take the flag out of the command");
        return Ok(decided);
    }
    let floor = operator_floor.unwrap_or(0);
    let why = match import {
        _ if floor == 0 => format!("{FIRST_START_FLAG} needs a vote floor above 0"),
        Ok(least) if floor >= least => {
            return Ok(GivenFloor {
                first_start: true,
                ..decided
            });
        }
        Ok(least) => format!(
            "{FIRST_START_FLAG} was given with vote floor {floor}, and the import shows higher views: the least accepted floor is {least}"
        ),
        Err(error) => format!("{FIRST_START_FLAG} was given, but {error}"),
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{why}. {START_OVER_HELP}"),
    ))
}

fn decide(
    vote_log_path: &Path,
    journal: JournalState,
    operator_floor: Option<u64>,
) -> io::Result<GivenFloor> {
    let as_before = GivenFloor::default();
    let wait = load_wait(vote_log_path)?;
    let Some(floor) = operator_floor else {
        return Ok(GivenFloor {
            waits: wait.is_some(),
            first_start: false,
            write: None,
        });
    };
    if let Some(wait) = wait {
        if wait.reason == WaitReason::OwnMessage {
            tracing::warn!(target: "n42::cl::vote_log", floor, own_view = wait.own_view, "the vote floor of the command is left out: this member waits for a commit above a message that its key signed elsewhere; take the floor out of the command");
            return Ok(GivenFloor {
                waits: true,
                first_start: false,
                write: None,
            });
        }
        // "This key signed nothing", of a member that knew of nothing yet.
        if floor == 0 && wait.given == 0 && wait.least <= 1 && wait.own_view == 0 {
            return Ok(as_before);
        }
        return Ok(GivenFloor {
            waits: true,
            first_start: false,
            write: raised(floor, wait)?,
        });
    }
    if floor == 0 {
        return Ok(as_before);
    }
    if let JournalState::Present(record) = journal
        && record.vote_floor != n42_consensus::VOTE_FLOOR_UNKNOWN
    {
        return Ok(as_before);
    }
    let dir = vote_log_path.parent().unwrap_or(Path::new("."));
    if let Some(found) = first_file_of(dir, &[NODE_STATE_NAMES])? {
        return Err(refused(format!(
            "vote floor {floor} was given, but the vote record of this member is lost: {} was used before ({found} is there) and holds no floor collected from view reports. What its key signed is unknown, and nothing here can check a floor against it. No floor is accepted in this data directory",
            dir.display()
        )));
    }
    Ok(GivenFloor {
        waits: true,
        first_start: false,
        write: Some(WaitRecord {
            given: floor,
            unproven: true,
            ..WaitRecord::after(&[0; 32], false)
        }),
    })
}

/// The log says that the member waits: what it says with `floor`, `None` when it is the
/// same.
fn raised(floor: u64, wait: WaitRecord) -> io::Result<Option<WaitRecord>> {
    if floor == wait.given {
        return Ok(None);
    }
    if wait.own_view > wait.given && floor <= wait.own_view {
        tracing::warn!(target: "n42::cl::vote_log", floor, own_view = wait.own_view, "the vote floor of the command is left out: this member waits for a commit above a message of its own key, which lies higher");
        return Ok(None);
    }
    if floor < wait.given {
        return Err(refused(format!(
            "vote floor {floor} was given, but this member waits with floor {} already: give that one, a higher one or none",
            wait.given
        )));
    }
    if wait.given == 0 && !wait.collected {
        return Err(refused(format!(
            "vote floor {floor} was given, but the vote record of this member is lost and it holds no floor collected from view reports: what its key signed is unknown, and nothing here can check a floor against it. No floor is accepted in this data directory"
        )));
    }
    if floor < wait.least {
        return Err(refused(format!(
            "vote floor {floor} was given, but the least floor of this member is {}",
            wait.least
        )));
    }
    if wait.barred {
        tracing::warn!(target: "n42::cl::vote_log", floor, own_view = wait.own_view, "a vote floor was given, but a message was lost beside one signed by this key: the floor ends nothing by itself");
    }
    Ok(Some(WaitRecord {
        given: floor,
        ..wait
    }))
}

/// Writes the log of a member that waits; nobody has it open.
fn write_whole(io: &dyn JournalIo, path: &Path, wait: &WaitRecord) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    p::replace_vote_log(io, path, &wait.encode())?;
    crate::qualification_abort_at("vote_log_replaced");
    io.sync_dir(JournalFile::VoteLog, path)?;
    crate::qualification_abort_at("given_floor_persisted");
    Ok(())
}

/// Holds a floor that was given in a new directory against what is stored there: it lies
/// above every view of a block or a certificate, or the start ends. `highest` is an error
/// where that cannot be read. Once per floor and directory; what comes later was followed.
pub fn prove_given_floor(
    vote_log_path: &Path,
    highest: impl FnOnce() -> Result<u64, String>,
) -> io::Result<()> {
    let Some(wait) = load_wait(vote_log_path)?.filter(|wait| wait.unproven) else {
        return Ok(());
    };
    lies_above(wait.given, highest())?;
    write_whole(
        &OsJournalIo,
        vote_log_path,
        &WaitRecord {
            unproven: false,
            ..wait
        },
    )
}

/// The floor of a first start is above `highest`, or the start ends.
pub fn lies_above(floor: u64, highest: Result<u64, String>) -> io::Result<u64> {
    match highest {
        Ok(highest) if floor > highest => Ok(highest),
        Ok(highest) => Err(refused(format!(
            "vote floor {floor} was given, but this directory stores a block or certificate of view {highest}: the least accepted floor is {}",
            highest.saturating_add(1)
        ))),
        Err(error) => Err(refused(format!(
            "vote floor {floor} was given, and the highest view of what is stored here cannot be read ({error})"
        ))),
    }
}

/// A start of the only validator of a set, before anything is written. With a lost record
/// it signs at once in a directory without any trace of a view; nobody else could show it
/// more. Everything else about a lost record is refused: a floor, a log that is there, a
/// snapshot, and what [`check_only_validator_followed_nothing`] finds. Returns whether the
/// record is lost.
pub fn check_only_validator(
    vote_log_path: &Path,
    journal: JournalState,
    operator_floor: Option<u64>,
    snapshot: bool,
) -> io::Result<bool> {
    if p::load_new_key(vote_log_path)? || p::load_journal_open(vote_log_path)? {
        return Ok(false);
    }
    let lost = match journal {
        JournalState::Missing => true,
        JournalState::Present(record) => record.is_empty(),
    };
    if !lost {
        return Ok(false);
    }
    let what = if let Some(floor) = operator_floor.filter(|floor| *floor > 0) {
        format!("vote floor {floor} was given to the only validator, whose vote record is lost")
    } else if vote_log_path.try_exists()? {
        "the vote log of the only validator shows no signature and no marker of a new key"
            .to_owned()
    } else if snapshot {
        "the vote record of the only validator is lost beside a consensus snapshot".to_owned()
    } else {
        return Ok(true);
    };
    Err(only_validator_refused(&what))
}

/// The second half, for a lost record, once it can be read what is stored: `followed` is
/// the highest view of it.
pub fn check_only_validator_followed_nothing(followed: Result<u64, String>) -> io::Result<()> {
    let what = match followed {
        Ok(0) => return Ok(()),
        Ok(view) => format!("something of view {view} is stored here"),
        Err(error) => format!("what is stored here cannot be read ({error})"),
    };
    Err(only_validator_refused(&format!(
        "the vote record of the only validator is lost, and {what}"
    )))
}

fn only_validator_refused(what: &str) -> io::Error {
    refused(format!(
        "{what}: what its key signed is unknown, and nobody else can show it"
    ))
}
