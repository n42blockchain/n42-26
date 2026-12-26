//! Writes the handover file of a consensus directory that no node uses any more.
//!
//! The directory gives one file, for one new directory. Every refusal comes before anything
//! is written. Then the mark that retires the directory is made durable, and only after it
//! the file gets its name, so that no file is given out by a directory that could still
//! sign. The vote record and the lock are read, never written.

use super::format::{
    BlockEntry, ChainPart, CommitEntry, Domain, FILE_NAME, FORMAT, HandoverFile, LockBlock,
    LockEntry, MAX_BLOCKS, MAX_TOTAL_BLOCK_BYTES, RecordHash, SignedParts, VERSION, encode,
    encode_qc,
};
use super::{Handover, HandoverError, Member, sha256};
use crate::block_journal::{BLOCK_JOURNAL_FILE, ReadOnlyJournal};
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE};
use crate::halt::{FINAL_HALT_FILE, HALT_FILE};
use crate::persistence::{self as p, RETIRED_FILE};
use crate::view_entry::{SlotState, load_view_entry};
use crate::wait_record::{load_signer_state, load_wait};
use crate::waiting_commits::load_waiting_commits;
use alloy_primitives::B256;
use n42_consensus::EntryCertificate;
use n42_consensus::protocol::quorum::verify_tc_with_profile;
use n42_jmt::snapshot::sync_parent_directory;
use n42_primitives::consensus::QuorumCertificate;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
const VOTE_LOG: &str = "vote_log.bin";
const SNAPSHOT: &str = "consensus_state.json";
const MARK_TAG: &str = "N42 handed over v1 ";

/// The fixed files of a consensus directory that say what the member did. The file names
/// each of them, there or not. The block journal is none: its blocks stand under `blocks`.
const RECORDS: [&str; 19] = [
    VOTE_LOG,
    "locked_qc.bin",
    SNAPSHOT,
    p::COMMITTED_HEAD_FILE,
    "view_entry.bin",
    "timeout_count.bin",
    crate::wait_record::SIGNER_STATE_FILE,
    crate::waiting_commits::WAITING_COMMITS_FILE,
    p::VOTE_RECORD_LOSS_FILE,
    p::VOTE_FLOOR_REQUEST_FILE,
    p::RESTORE_CORRUPTION_MARKER_FILE,
    HALT_FILE,
    FINAL_HALT_FILE,
    DIVERGENCE_FLAG_FILE,
    FORK_EVIDENCE_FILE,
    crate::void_views::VOID_VIEWS_FILE,
    crate::first_start::FIRST_START_FILE,
    super::start::START_FILE,
    crate::consensus_state::EQUIVOCATIONS_FILE,
];

/// In a retired directory, for a program that does not know [`RETIRED_FILE`]: a validator of
/// a Profile-1 chain never starts beside a file of this name.
pub(super) const BAR_FILE: &str = "epoch_schedule.json";
const BAR_TEXT: &str = "RETIRED. This validator's key signs from another directory (see the file handed_over). Do not remove this file, and start no node here: the key would sign twice.\n";

/// Files that say that the member has halted, or that its state failed a check.
const HALTS: [&str; 5] = [
    HALT_FILE,
    FINAL_HALT_FILE,
    DIVERGENCE_FLAG_FILE,
    FORK_EVIDENCE_FILE,
    p::RESTORE_CORRUPTION_MARKER_FILE,
];

#[derive(Debug)]
pub struct Request<'a> {
    /// The consensus directory of the member that has ended.
    pub dir: &'a Path,
    /// The directory of the file; it must not exist.
    pub out: &'a Path,
    pub member: &'a Member,
    /// Every log of the member since its first start in `dir`; with the note of the first
    /// start those that there are.
    pub logs: &'a [PathBuf],
    /// Unix seconds; an export made again keeps those of the first one.
    pub now: u64,
    pub tool_version: &'a str,
}

#[derive(Debug)]
pub struct Exported {
    pub file: HandoverFile,
    /// Of `handover.json`.
    pub sha256: B256,
    /// The lowest floor that a start with the file takes.
    pub least_floor: u64,
    /// Processes of other users: whether one has the directory open is not known.
    pub unseen: usize,
}

/// What a retired directory says of its file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mark {
    pub sha256: B256,
    pub created_at: u64,
    /// Of the program that made the file.
    pub tool_version: String,
}

fn whole(what: impl std::fmt::Display) -> HandoverError {
    HandoverError::NotWhole(what.to_string())
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> HandoverError + '_ {
    move |source| HandoverError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Reads the mark; `None` in a directory that is not retired. One that was retired in
/// another way gave no file and gives none.
pub fn read_mark(dir: &Path) -> Result<Option<Mark>, HandoverError> {
    let path = dir.join(RETIRED_FILE);
    let text = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(at(&path)(error)),
    };
    let mark = text
        .strip_prefix(MARK_TAG)
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|rest| {
            let mut words = rest.split(' ');
            let mark = Mark {
                sha256: words.next()?.parse().ok()?,
                created_at: words.next()?.parse().ok()?,
                tool_version: words.next()?.to_owned(),
            };
            words.next().is_none().then_some(mark)
        });
    mark.map(Some).ok_or_else(|| {
        whole(format!(
            "{} says that it is retired and names no handover file",
            path.display()
        ))
    })
}

/// Checks the directory and writes its file to `out`.
pub fn export(request: &Request<'_>) -> Result<Exported, HandoverError> {
    export_with(request, &|_| Ok(()))
}

/// Every check of [`export`]. Writes nothing.
pub fn check(request: &Request<'_>) -> Result<Exported, HandoverError> {
    let (_held, unseen) = hold(request)?;
    Ok(prepare(request)?.exported(request.member, unseen))
}

/// The lock on the directory: as long as it lives no node starts there. A program that takes
/// no lock is found by its open files; also gives how many processes could not be looked into.
fn hold(request: &Request<'_>) -> Result<(crate::dir_lock::Held, usize), HandoverError> {
    let dir = request.dir;
    if !dir.join(VOTE_LOG).is_file() {
        return Err(whole(format!("{} holds no vote log", dir.display())));
    }
    refuse_output(dir, request.out)?;
    let held = crate::dir_lock::take(dir).map_err(at(dir))?;
    let unseen = nobody_in(dir)?;
    Ok((held, unseen))
}

fn nobody_in(dir: &Path) -> Result<usize, HandoverError> {
    // A process that is just being started has the files of its parent for a moment.
    let mut looks = 1;
    loop {
        match refuse_open(dir) {
            Ok(unseen) => return Ok(unseen),
            Err(error) if looks == 3 => return Err(error),
            Err(_) => looks += 1,
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Refuses a directory in which another process has a file open.
fn refuse_open(dir: &Path) -> Result<usize, HandoverError> {
    let (proc, own) = (Path::new("/proc"), std::process::id().to_string());
    let dir = dir.canonicalize().map_err(at(dir))?;
    let mut unseen = 0;
    for process in std::fs::read_dir(proc).map_err(at(proc))? {
        let process = process.map_err(at(proc))?;
        let pid = process.file_name().to_string_lossy().into_owned();
        if pid == own || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let files = match std::fs::read_dir(process.path().join("fd")) {
            Ok(files) => files,
            // It has ended.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                unseen += 1;
                continue;
            }
        };
        let open = files
            .flatten()
            .filter_map(|file| std::fs::read_link(file.path()).ok())
            .find(|file| file.starts_with(&dir));
        if let Some(open) = open {
            return Err(whole(format!(
                "process {pid} has {} open: end the member first",
                open.display()
            )));
        }
    }
    Ok(unseen)
}

/// The file before it is written.
struct Prepared {
    file: HandoverFile,
    raw: Vec<u8>,
    sha256: B256,
    blocks: Vec<Vec<u8>>,
    /// The directory gave this file before.
    again: bool,
}

impl Prepared {
    fn exported(self, member: &Member, unseen: usize) -> Exported {
        let highest = self.file.signed_up_to.max(self.file.lock.view);
        Exported {
            least_floor: member.view_after_tc(highest),
            sha256: self.sha256,
            file: self.file,
            unseen,
        }
    }
}

fn prepare(request: &Request<'_>) -> Result<Prepared, HandoverError> {
    let Request { dir, member, .. } = *request;
    if dir.join(super::seal::USED_FILE).symlink_metadata().is_ok() {
        return Err(HandoverError::Used);
    }
    let mark = read_mark(dir)?;
    match std::fs::read(dir.join(BAR_FILE)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(text) if mark.is_some() && text == BAR_TEXT.as_bytes() => {}
        Ok(_) => return Err(whole(format!("{BAR_FILE} is there"))),
        Err(error) => return Err(at(&dir.join(BAR_FILE))(error)),
    }
    let noted = check_note(dir, member)?;
    let logged = check_logs(dir, member, request.logs, noted)?;
    let records = hash_records(dir)?;
    let (mut file, blocks) = collect(dir, member, records)?;
    if logged > file.signed_up_to {
        return Err(whole(format!(
            "the logs show a signature in view {logged}, and the directory knows of none above \
             view {}: it is older than its logs",
            file.signed_up_to
        )));
    }
    (file.created_at, file.tool_version) = match &mark {
        Some(mark) => (mark.created_at, mark.tool_version.clone()),
        None => (request.now, request.tool_version.to_owned()),
    };
    let raw = encode(&mut file)?;
    let made = sha256(&raw);
    if let Some(mark) = &mark
        && mark.sha256 != made
    {
        return Err(HandoverError::OtherFile { given: mark.sha256 });
    }
    Ok(Prepared {
        file,
        raw,
        sha256: made,
        blocks,
        again: mark.is_some(),
    })
}

/// [`export`]; `step` is called before each durable step (tests stop there).
pub(super) fn export_with(
    request: &Request<'_>,
    step: &dyn Fn(&str) -> Result<(), HandoverError>,
) -> Result<Exported, HandoverError> {
    let Request {
        dir, out, member, ..
    } = *request;
    let (_held, unseen) = hold(request)?;
    let prepared = prepare(request)?;
    let (file, made) = (&prepared.file, prepared.sha256);

    // The JSON has another name until the directory is retired.
    let name = out.file_name().unwrap_or_default().to_string_lossy();
    let part = out.with_file_name(format!("{name}.part-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&part)
        .map_err(at(&part))?;
    for (entry, bytes) in file.blocks.iter().zip(&prepared.blocks) {
        write_new(&part.join(entry.file_name()), bytes)?;
    }
    let unfinished = part.join(format!("{FILE_NAME}.unfinished"));
    write_new(&unfinished, &prepared.raw)?;
    // What the new member will check, checked before the directory is retired.
    Handover::from_parts(&part, file.clone(), made).verify(member)?;
    if hash_records(dir)? != file.records {
        return Err(whole("a record changed while the file was made"));
    }

    step("mark")?;
    if !prepared.again {
        let tmp = dir.join(format!("{RETIRED_FILE}.part-{}", std::process::id()));
        let text = format!(
            "{MARK_TAG}{made} {} {}\n",
            file.created_at, file.tool_version
        );
        write_new(&tmp, text.as_bytes())?;
        let path = dir.join(RETIRED_FILE);
        std::fs::rename(&tmp, &path).map_err(at(&path))?;
    }
    sync_parent_directory(&dir.join(RETIRED_FILE)).map_err(at(dir))?;
    step("bar")?;
    let bar = dir.join(BAR_FILE);
    if !bar.exists() {
        let tmp = dir.join(format!("{BAR_FILE}.part-{}", std::process::id()));
        write_new(&tmp, BAR_TEXT.as_bytes())?;
        std::fs::rename(&tmp, &bar).map_err(at(&bar))?;
    }
    sync_parent_directory(&bar).map_err(at(&bar))?;
    // One that came past the bar before it was there. The same command goes on after its end.
    nobody_in(dir)?;
    // One that has signed and ended since.
    if hash_records(dir)? != file.records {
        return Err(whole("a record changed while the directory was retired"));
    }
    step("file")?;
    let json = part.join(FILE_NAME);
    std::fs::rename(&unfinished, &json).map_err(at(&json))?;
    sync_parent_directory(&json).map_err(at(&json))?;
    step("name")?;
    std::fs::rename(&part, out).map_err(at(out))?;
    sync_parent_directory(out).map_err(at(out))?;
    Ok(prepared.exported(member, unseen))
}

/// The file goes to a new directory outside the one that is retired.
fn refuse_output(dir: &Path, out: &Path) -> Result<(), HandoverError> {
    if out.symlink_metadata().is_ok() {
        return Err(whole(format!("{} is there already", out.display())));
    }
    let above = match out.parent() {
        Some(above) if !above.as_os_str().is_empty() => above,
        _ => Path::new("."),
    };
    let above = above.canonicalize().map_err(at(above))?;
    let dir = dir.canonicalize().map_err(at(dir))?;
    if out.file_name().is_none() || above.starts_with(&dir) {
        return Err(whole(format!(
            "{} has to be a new directory outside {}",
            out.display(),
            dir.display()
        )));
    }
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), HandoverError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(at(path))?;
    file.write_all(bytes).map_err(at(path))?;
    file.sync_all().map_err(at(path))
}

/// The hash of every record file as it is now.
pub fn hash_records(dir: &Path) -> Result<Vec<RecordHash>, HandoverError> {
    RECORDS.iter().map(|name| hash_file(dir, name)).collect()
}

pub(super) fn hash_file(dir: &Path, name: &str) -> Result<RecordHash, HandoverError> {
    let path = dir.join(name);
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let len = match File::open(&path) {
        Ok(mut file) => {
            // The hash is of what a loss of power leaves, too.
            file.sync_all().map_err(at(&path))?;
            Some(io::copy(&mut file, &mut HashWriter(&mut hasher)).map_err(at(&path))?)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(at(&path)(error)),
    };
    Ok(RecordHash {
        name: name.to_owned(),
        len,
        sha256: len.map(|_| B256::from_slice(&sha2::Digest::finalize(hasher))),
    })
}

struct HashWriter<'a>(&'a mut sha2::Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        sha2::Digest::update(self.0, bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The line of a start that opens the block journal, with the path and the number of
/// records in it. The journal is empty at later starts too; the snapshot isn't missing.
const JOURNAL_LINE: &str = "AM35 block journal opened";
const TORN_LINE: &str = "block journal: dropped a torn or damaged tail";
const FRESH_LINE: &str = "no consensus snapshot found, starting fresh";
const INDEX_LINE: &str = "validator identity resolved";
const SIGNATURE_LINE: &str = "own signature kind=";
/// The first bytes of a gzip, zstd, xz and bzip2 file.
const PACKED: [&[u8]; 4] = [
    &[0x1f, 0x8b],
    &[0x28, 0xb5, 0x2f, 0xfd],
    &[0xfd, b'7', b'z', b'X', b'Z'],
    b"BZh",
];

/// Whether the directory has the note of its first start, which stands for the old logs. A
/// note with a halt, of another chain or key, or a damaged one gives no file.
fn check_note(dir: &Path, member: &Member) -> Result<bool, HandoverError> {
    let Some(note) = crate::first_start::load(dir).map_err(at(dir))? else {
        return Ok(false);
    };
    let name = crate::first_start::FIRST_START_FILE;
    if let Some(halt) = note.halts.first() {
        return Err(whole(format!("{name} has a halt: {}", halt.what)));
    }
    let key = member.validators.get_public_key(member.index);
    if !key.is_ok_and(|key| key.to_bytes()[..] == note.public_key[..]) {
        return Err(whole(format!(
            "{name} is not of validator {}",
            member.index
        )));
    }
    if note.genesis_hash != member.genesis_hash {
        return Err(whole(format!("{name} is of another chain")));
    }
    Ok(true)
}

/// Looks for halts in every log, for a start with another index, and, unless the first
/// start is `noted`, for that one in this directory. Gives the highest view that the logs
/// name for a signature.
fn check_logs(
    dir: &Path,
    member: &Member,
    logs: &[PathBuf],
    noted: bool,
) -> Result<u64, HandoverError> {
    let refuse = |what: String| Err(HandoverError::Logs(what));
    let journal = dir.join(BLOCK_JOURNAL_FILE);
    let journal = journal.canonicalize().unwrap_or(journal);
    let (mut first_start, mut index_seen, mut signed) = (false, false, 0);
    for path in logs {
        let mut lines = BufReader::with_capacity(1 << 20, File::open(path).map_err(at(path))?);
        let head = lines.fill_buf().map_err(at(path))?;
        if PACKED.iter().any(|packed| head.starts_with(packed)) {
            return refuse(format!(
                "{} is compressed; give it unpacked",
                path.display()
            ));
        }
        // Of the start that is read.
        let (mut torn, mut empty) = (false, false);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            if lines.read_until(b'\n', &mut raw).map_err(at(path))? == 0 {
                break;
            }
            let line = plain(&raw);
            let halted = (crate::stop_lines::STOP_LINES.iter()).any(|stop| line.contains(*stop));
            // Heard its own key and could not write it down: only the log knows.
            let unwritten = line.contains(n42_consensus::SIGNED_ELSEWHERE)
                && field(&line, "written") == Some("false");
            if halted || unwritten {
                return refuse(format!(
                    "{} has the line of a halt: {}",
                    path.display(),
                    line.trim_end()
                ));
            }
            if line.contains(TORN_LINE) {
                torn = true;
            } else if line.contains(JOURNAL_LINE) {
                empty = !torn
                    && field(&line, "records") == Some("0")
                    && field(&line, "path")
                        .is_some_and(|path| same_file(Path::new(path), &journal));
                torn = false;
            } else if line.contains(FRESH_LINE) {
                first_start |= empty;
                empty = false;
            } else if line.contains(SIGNATURE_LINE) {
                // The line of the event before it names a view too.
                let own = line.find(SIGNATURE_LINE).map_or("", |from| &line[from..]);
                let Some(view) = field(own, "view").and_then(|view| view.parse().ok()) else {
                    return refuse(format!("{}: {}", path.display(), line.trim_end()));
                };
                signed = signed.max(view);
            } else if line.contains(INDEX_LINE)
                && let Some(index) = field(&line, "validator_index")
            {
                if index != member.index.to_string() {
                    return refuse(format!(
                        "{} is of validator {index}, and the file is asked for {}",
                        path.display(),
                        member.index
                    ));
                }
                index_seen = true;
            }
        }
    }
    if !noted && (!first_start || !index_seen) {
        return refuse(format!(
            "the first start of validator {} with the journal {} is in none of the {} logs \
             given, and the directory has no first_start.json; all logs since then are needed",
            member.index,
            journal.display(),
            logs.len()
        ));
    }
    Ok(signed)
}

fn same_file(named: &Path, journal: &Path) -> bool {
    named.canonicalize().is_ok_and(|named| named == journal) || named == journal
}

/// The value of `name=value` in a log line.
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
}

/// A log line without the escape sequences of a terminal.
fn plain(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut parts = text.split('\u{1b}');
    let mut line = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let end = part.find(|at: char| at.is_ascii_alphabetic());
        line.push_str(end.map_or("", |end| &part[end + 1..]));
    }
    line
}

/// Everything the file says but its time, version and checksum; and the block files.
fn collect(
    dir: &Path,
    member: &Member,
    records: Vec<RecordHash>,
) -> Result<(HandoverFile, Vec<Vec<u8>>), HandoverError> {
    for name in HALTS
        .iter()
        .flat_map(|name| [(*name).to_owned(), format!("{name}.tmp")])
    {
        // Anything but "not there" counts as there.
        let found = dir.join(&name).symlink_metadata();
        if !matches!(&found, Err(error) if error.kind() == io::ErrorKind::NotFound) {
            return Err(whole(format!("the member has halted: {name} is there")));
        }
    }
    let log = dir.join(VOTE_LOG);
    let snapshot_path = dir.join(SNAPSHOT);
    let snapshot = p::load_consensus_state(&snapshot_path).map_err(whole)?;
    // The checks of a start.
    if let Some(kept) = &snapshot {
        let set = member.validators.validator_infos();
        p::profile1_snapshot_names_genesis_set(&set, member.validators.fault_tolerance(), kept)
            .map_err(whole)?;
    }
    p::refuse_cut_vote_log(&log).map_err(whole)?;
    if load_wait(&log).map_err(whole)?.is_some() {
        return Err(whole(
            "the member waits for a commit; it has to come back first",
        ));
    }
    if p::load_vote_floor_request(&log).map_err(whole)?.is_some() {
        return Err(whole(
            "a start with a vote floor was cut off; let the member start once",
        ));
    }
    let state = p::classify_journal(&log).map_err(whole)?;
    let state = p::journal_beside_snapshot(state, snapshot.as_ref());
    let p::JournalState::Present(record) = state else {
        return Err(HandoverError::NoSignature);
    };
    if record.vote_floor == n42_consensus::VOTE_FLOOR_UNKNOWN {
        return Err(whole(
            "the vote record was lost and the member has no floor yet",
        ));
    }
    p::refuse_older_vote_log(&log, None).map_err(whole)?;
    p::refuse_votes_without_snapshot(&log, snapshot.as_ref()).map_err(whole)?;
    p::refuse_missing_lock_file(&log).map_err(whole)?;
    if p::timeout_count_damaged(&log) {
        return Err(whole("timeout_count.bin is damaged"));
    }

    let kept = snapshot.as_ref();
    let vote = record.last_voted_view;
    let commit_vote = record.last_commit_voted_view;
    let timeout = record.last_timeout_view;
    // The log is written first.
    if let Some(kept) = kept
        && (kept.last_voted_view > vote || kept.last_commit_voted_view > commit_vote)
    {
        return Err(whole(
            "the snapshot knows of a later vote than the vote log; let the member run until it \
             has voted again",
        ));
    }
    if vote == 0 && commit_vote == 0 && timeout == 0 {
        return Err(HandoverError::NoSignature);
    }

    let mut certificates = Certificates {
        member,
        blocks: BTreeMap::new(),
    };
    // The lock on record.
    let snapshot_lock = kept.map_or_else(QuorumCertificate::genesis, |kept| kept.locked_qc.clone());
    let durable = p::load_durable_lock(&log).map_err(whole)?;
    let stored = p::restart_lock(snapshot_lock, durable, commit_vote).map_err(whole)?;
    let stored = certificates.check(stored, None)?;
    // The commits.
    let marker = p::load_committed_head(&log).map_err(whole)?;
    let mut commit = None;
    let engines = kept.map(|kept| kept.last_committed_qc.clone());
    let marked = marker.as_ref().map_or(0, |qc| qc.view);
    for qc in [marker, engines].into_iter().flatten() {
        commit = higher(commit, certificates.check(qc, Some(Domain::Commit))?);
    }
    let commit_view = commit.as_ref().map_or(0, |(qc, _)| qc.view);
    // The engine knows a commit before its block has its place in the chain.
    let waiting = crate::waiting_commits::waiting_commits_path(&log);
    if commit_view > marked || !load_waiting_commits(&waiting).map_err(whole)?.is_empty() {
        return Err(whole(
            "a commit waits for its place in the chain; let the member run until it has it",
        ));
    }
    for entry in std::fs::read_dir(dir).map_err(at(dir))? {
        let name = entry.map_err(at(dir))?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&format!(
            "{}.unread",
            crate::waiting_commits::WAITING_COMMITS_FILE
        )) {
            return Err(whole(format!(
                "{name} could not be read by an earlier start"
            )));
        }
    }
    // The certificates by which the last views were entered.
    let load = load_view_entry(&log);
    let damaged = load
        .slots
        .iter()
        .any(|slot| matches!(slot, SlotState::Damaged(_)));
    if load.read_error.is_some() || damaged {
        return Err(whole(
            "view_entry.bin is damaged and may have named a higher view; let the member run \
             until it has entered another view",
        ));
    }
    let (mut entry_view, mut entry) = (0, None);
    for slot in load.slots {
        let SlotState::Valid { cert, .. } = slot else {
            continue;
        };
        let (view, qc) = match *cert {
            EntryCertificate::Qc(qc) => (qc.view.saturating_add(1), Some(qc)),
            EntryCertificate::Tc(tc) => {
                verify_tc_with_profile(&tc, &member.validators, member.signing).map_err(
                    |error| whole(format!("the certificate in view_entry.bin: {error}")),
                )?;
                (member.view_after_tc(tc.view), Some(tc.high_qc))
            }
            EntryCertificate::Jc(jc) => (jc.enter(), None),
        };
        entry_view = entry_view.max(view);
        if let Some(qc) = qc {
            entry = higher(entry, certificates.check(qc, None)?);
        }
    }

    let signer = load_signer_state(&log).map_err(whole)?;
    let floor = record
        .vote_floor
        .max(signer.map_or(0, |signer| signer.floor));
    let backed = higher(stored, commit.clone());
    if floor > 0 && backed.as_ref().is_none_or(|(qc, _)| qc.view <= floor) {
        return Err(whole(format!(
            "its lock is not above its vote floor {floor}; let the member run until it is"
        )));
    }
    let Some((lock, domain)) = higher(backed, entry) else {
        return Err(whole("it holds no certificate above genesis"));
    };

    let counted = p::load_timeout_count(&log).map_or(0, |(view, _)| view);
    // A commit or a lock leads to the next view, where a view report may name it.
    let led_to = lock.view.max(commit_view).saturating_add(1);
    let entered = entry_view
        .max(counted)
        .max(led_to)
        .max(kept.map_or(0, |kept| kept.current_view));
    let named = |view: u64| (view > 0).then_some(view);
    let signed_parts = SignedParts {
        vote: named(vote),
        commit_vote: named(commit_vote),
        timeout: named(timeout),
        // Not kept by itself: the leader's own vote is on record before it seals.
        proposal: None,
        floor: named(floor),
        entered: named(entered),
    };
    let signed_up_to = [
        vote,
        commit_vote,
        timeout,
        floor,
        entered,
        signer.map_or(0, |signer| signer.base),
    ];

    let journal = ReadOnlyJournal::open(&dir.join(BLOCK_JOURNAL_FILE)).map_err(whole)?;
    let commit = commit.map(|(qc, _)| qc);
    let chain = Chain::read(journal.as_ref(), member, &lock, commit.as_ref())?;
    let commit = match commit {
        Some(qc) => Some(CommitEntry {
            hash: qc.block_hash,
            height: chain.height,
            view: qc.view,
            qc: encode_qc(&qc).map_err(HandoverError::Commit)?,
        }),
        None => None,
    };
    let (blocks, bytes) = chain.blocks.into_iter().unzip();
    let file = HandoverFile {
        format: FORMAT.to_owned(),
        version: VERSION,
        chain_id: member.chain_id,
        genesis_hash: member.genesis_hash,
        epoch: member.epoch(lock.view),
        validator_set_hash: member.validator_set_hash(),
        member_index: member.index,
        public_key: member.public_key()?.to_vec().into(),
        signed_up_to: signed_up_to.into_iter().max().unwrap_or(0),
        signed_parts,
        records,
        lock: LockEntry {
            domain,
            view: lock.view,
            qc: encode_qc(&lock).map_err(HandoverError::Lock)?,
        },
        commit,
        lock_block: chain.lock_block,
        chain: chain.part,
        blocks,
        created_at: 0,
        client: "n42-26".to_owned(),
        tool_version: String::new(),
        checksum: B256::ZERO,
    };
    Ok((file, bytes))
}

type Certificate = Option<(QuorumCertificate, Domain)>;

/// The one of the higher view; of two in one view the first.
fn higher(first: Certificate, second: Certificate) -> Certificate {
    match (&first, &second) {
        (Some((a, _)), Some((b, _))) if b.view > a.view => second,
        (None, _) => second,
        _ => first,
    }
}

/// The certificates of the directory: each verified, and no two blocks in one view.
struct Certificates<'a> {
    member: &'a Member,
    blocks: BTreeMap<u64, B256>,
}

impl Certificates<'_> {
    /// `None` for the placeholder of the genesis block.
    fn check(
        &mut self,
        qc: QuorumCertificate,
        wanted: Option<Domain>,
    ) -> Result<Certificate, HandoverError> {
        if qc.view == 0 {
            return Ok(None);
        }
        let domain = self.member.domain_of(&qc)?;
        if wanted.is_some_and(|wanted| wanted != domain) {
            return Err(whole(format!(
                "the committed head of view {} has no commit certificate",
                qc.view
            )));
        }
        let block = *self.blocks.entry(qc.view).or_insert(qc.block_hash);
        if block != qc.block_hash {
            return Err(whole(format!(
                "view {} has two certified blocks, {block} and {}",
                qc.view, qc.block_hash
            )));
        }
        Ok(Some((qc, domain)))
    }
}

/// The blocks between the commit and the lock, as far as the directory holds them.
struct Chain {
    /// Of the commit, when it is known.
    height: Option<u64>,
    lock_block: LockBlock,
    part: ChainPart,
    blocks: Vec<(BlockEntry, Vec<u8>)>,
}

impl Chain {
    fn read(
        journal: Option<&ReadOnlyJournal>,
        member: &Member,
        lock: &QuorumCertificate,
        commit: Option<&QuorumCertificate>,
    ) -> Result<Self, HandoverError> {
        let get = |hash: &B256| match journal {
            Some(journal) => journal.get(hash).map_err(whole),
            None => Ok(None),
        };
        let (base, mut height) = match commit {
            Some(commit) => {
                let hash = commit.block_hash;
                (hash, get(&hash)?.map(|record| record.number))
            }
            None => (member.genesis_hash, Some(0)),
        };
        let (mut blocks, mut next, mut total) = (Vec::new(), lock.block_hash, 0u64);
        while next != base && blocks.len() < MAX_BLOCKS {
            let Some(record) = get(&next)? else { break };
            let (number, hash, parent) = (record.number, record.block_hash, record.parent_hash);
            if height.is_some_and(|height| number <= height) {
                return Err(whole(format!(
                    "the lock's block {} is not above the committed one {base}",
                    lock.block_hash
                )));
            }
            let rlp = crate::journal_bodies::wire_body(record).map_err(whole)?;
            let (entry, raw) = BlockEntry::of(number, hash, &rlp, member.genesis_hash)?;
            total += entry.len;
            if total > MAX_TOTAL_BLOCK_BYTES {
                break;
            }
            blocks.push((entry, raw));
            next = parent;
        }
        blocks.reverse();
        let whole_chain = next == base;
        if whole_chain && let Some((lowest, _)) = blocks.first() {
            height = lowest.number.checked_sub(1);
        }
        let lock_block = match blocks.is_empty() {
            false => LockBlock::InFile,
            true if whole_chain => LockBlock::Committed,
            true => LockBlock::Missing,
        };
        Ok(Self {
            height,
            lock_block,
            part: match whole_chain {
                true => ChainPart::Whole,
                false => ChainPart::Part,
            },
            blocks,
        })
    }
}
