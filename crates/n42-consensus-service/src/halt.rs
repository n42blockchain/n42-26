//! E12: the deferred-execution safety halt of a Profile-1 node.
//!
//! A node halts (stops importing, voting and producing) when it holds proof
//! that the committed chain and its own execution disagree:
//!
//! - **carried fields**: a committed block (consensus committed it here, or
//!   it carries a CommitQC) whose carried execution fields differ from this
//!   node's result for its parent (A10). Either this node's execution or a
//!   quorum's differs from the standard; continuing would build on a state
//!   this node cannot vouch for.
//! - **conflicting commit**: two committed blocks at one height with
//!   different hashes, or a committed block that does not extend this node's
//!   committed chain (SYNC §3.3 "conflict" and "equivocation").
//!
//! - **unexecutable**: a committed block that this node's execution refused for any other
//!   reason, before the commit or after it.
//!
//! Two more halts come from this node's own key ([`n42_consensus::OwnKeyHalt`]): it was
//! heard elsewhere for the second time, or it signed two blocks in one view.
//!
//! The evidence is written durably to `profile1_halt.json` in the consensus
//! data directory before anything else happens, and the gauge
//! `n42_profile1_halted` is set to 1. A node that starts with that file
//! present starts halted. There is no automatic resume.
//!
//! **What people do.** The evidence file names the block, its parent, the field
//! that differs, both values and the commit QC. It stays where it is. Whether
//! and how the node comes back is decided by the chain's operations owner.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use alloy_primitives::B256;
use serde::{Deserialize, Serialize};

use crate::stop_lines::{HALT_STILL_UNWRITTEN, HALT_UNWRITTEN, HALTED, STARTING_HALTED};

/// The file name of the halt evidence in the consensus data directory.
pub const HALT_FILE: &str = "profile1_halt.json";

/// The second copy of evidence that stands for good in its directory
/// ([`HaltReason::is_final`]): without the first file the node is halted all the same.
pub const FINAL_HALT_FILE: &str = "profile1_halt_final.json";

/// What a halt is based on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HaltReason {
    /// A committed block carries fields that are not this node's result for
    /// its parent.
    CarriedFields {
        /// The committed block.
        block: B256,
        /// Its parent.
        parent: B256,
        /// The first field that differs.
        field: String,
        /// The carried value of every deferred field.
        carried: serde_json::Value,
        /// This node's result for the parent.
        own: serde_json::Value,
    },
    /// Two committed blocks at one height, or a committed block off this
    /// node's committed chain.
    ConflictingCommit {
        /// Block height.
        number: u64,
        /// The block this node committed first.
        committed: B256,
        /// The conflicting block.
        conflicting: B256,
    },
    /// This node's execution refused a committed block.
    Unexecutable {
        /// The committed block.
        block: B256,
        /// What the execution layer said.
        error: String,
    },
    /// A message of this node's key came, above all that the node signed, and not for the
    /// first time in this directory.
    SecondSigner {
        /// Its view.
        view: u64,
        /// How often that was so.
        count: u32,
        /// The vote log says that the node waits for a commit above it.
        written: bool,
    },
    /// A message of this node's key came for another block than the one the node signed for
    /// in that view, by the same kind.
    OwnDoubleSignature {
        view: u64,
        /// The kind: proposal, vote or commit_vote.
        signed: String,
        /// The block that this node signed for.
        own: B256,
        /// The other one.
        heard: B256,
        /// The bytes that the message signs, and its signature: whoever has the public key
        /// can check it.
        heard_message: String,
        heard_signature: String,
    },
    /// The evidence file is there and cannot be read: which halt it was is not
    /// known.
    Unreadable {
        /// Why not.
        error: String,
    },
}

impl HaltReason {
    /// Which halt it is, in the words of the log.
    pub fn text(&self) -> &'static str {
        match self {
            Self::CarriedFields { .. } => {
                "this node's own execution differs from what a committed block carries"
            }
            Self::ConflictingCommit { .. } => {
                "a committed block conflicts with this node's committed chain"
            }
            Self::Unexecutable { .. } => {
                "this node's own execution refuses a committed block"
            }
            Self::SecondSigner { .. } => {
                "this node's key has signed elsewhere, and not for the first time: a second process or a copied directory is at work"
            }
            Self::OwnDoubleSignature { .. } => {
                "this node's key has signed two blocks in one view: a second process or a copied directory is at work"
            }
            Self::Unreadable { .. } => {
                "the halt evidence on disk cannot be read, so which halt it was is not known"
            }
        }
    }

    /// Whether the halt stands for good in its data directory: without its file too the
    /// node is halted. After a second signer it waits instead, for a commit above the
    /// message that was heard; its vote log says so, if it could be written.
    pub fn is_final(&self) -> bool {
        !matches!(self, Self::SecondSigner { written: true, .. })
    }
}

/// Added to [`HALT_ADVICE`] for a halt that is final.
const FINAL_ADVICE: &str = ". This data directory signs nothing any more, whatever file is \
     taken away: the way back is a new directory, on their word only";

/// What a halted node does not do, and what people do about it.
const HALT_ADVICE: &str = "This node does not import, vote or propose. Leave the evidence \
     file where it is and ask the chain's operations owner";

/// The evidence of a halt, as written to [`HALT_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltEvidence {
    /// What was proven.
    pub reason: HaltReason,
    /// The consensus view of the committed block.
    pub view: u64,
    /// Its commit QC, when there is one.
    pub commit_qc: Option<serde_json::Value>,
    /// Wall-clock time of the halt (ms since the Unix epoch).
    pub at_unix_ms: u64,
}

/// The halt latch: once tripped it stays tripped for the process, and on
/// disk as long as the evidence file is there.
#[derive(Debug)]
pub struct Halt {
    path: Option<PathBuf>,
    evidence: Mutex<Option<HaltEvidence>>,
    /// The evidence is held but its file is not written yet.
    unwritten: AtomicBool,
}

impl Halt {
    /// A latch whose evidence goes to `dir/`[`HALT_FILE`]; halted at once if
    /// the file is there. An unreadable file also halts: evidence is never
    /// discarded because it cannot be parsed.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join(HALT_FILE);
        // The first file that can be read says which halt it was; one that cannot halts too.
        let mut evidence: Option<HaltEvidence> = None;
        for file in [&dir.join(FINAL_HALT_FILE), &path] {
            let bytes = match std::fs::read(file) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            match serde_json::from_slice(&bytes) {
                Ok(read) => {
                    evidence = Some(read);
                    break;
                }
                Err(error) => {
                    evidence.get_or_insert(HaltEvidence {
                        reason: HaltReason::Unreadable {
                            error: error.to_string(),
                        },
                        view: 0,
                        commit_qc: None,
                        at_unix_ms: 0,
                    });
                }
            }
        }
        let halt = Self {
            path: Some(path),
            // A file of the two that is gone is written again.
            unwritten: AtomicBool::new(evidence.is_some()),
            evidence: Mutex::new(evidence),
        };
        halt.ensure_written();
        halt.publish();
        Ok(halt)
    }

    /// A latch that keeps its evidence in memory only (tests).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            evidence: Mutex::new(None),
            unwritten: AtomicBool::new(false),
        }
    }

    /// The evidence, if halted.
    pub fn evidence(&self) -> Option<HaltEvidence> {
        self.evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether this node is halted.
    pub fn is_halted(&self) -> bool {
        self.evidence().is_some()
    }

    /// Halts with `evidence`; the first evidence is kept. The file is written
    /// and synced before this returns; a write failure is logged and the
    /// node halts anyway. The halted loop then tries again
    /// ([`Self::ensure_written`]): without the file a restart is not halted.
    pub fn trip(&self, evidence: HaltEvidence) {
        let mut held = self
            .evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held.is_some() {
            return;
        }
        self.log(HALTED, &evidence);
        // Until the write is through a restart would not be halted.
        self.unwritten.store(self.path.is_some(), Ordering::SeqCst);
        let written = self.path.as_deref().map(|path| write_all(path, &evidence));
        if let (Some(path), Some(Err(error))) = (&self.path, written) {
            error.log(path, &format!("{HALT_UNWRITTEN}. Do not restart this node: without the file it would not start halted"));
        } else {
            self.unwritten.store(false, Ordering::SeqCst);
        }
        *held = Some(evidence);
        drop(held);
        self.publish();
    }

    /// Writes the evidence file if an earlier write failed. Returns whether
    /// a restart would find the halt (`true` also when not halted).
    pub fn ensure_written(&self) -> bool {
        if !self.unwritten.load(Ordering::SeqCst) {
            return true;
        }
        let (Some(path), Some(evidence)) = (&self.path, self.evidence()) else {
            return true;
        };
        match write_all(path, &evidence) {
            Ok(written) => {
                self.unwritten.store(false, Ordering::SeqCst);
                if written {
                    tracing::warn!(target: "n42::profile1", file = %path.display(), "the halt evidence is written now");
                }
                true
            }
            Err(error) => {
                error.log(path, &format!("{HALT_STILL_UNWRITTEN}: do not restart this node"));
                false
            }
        }
    }

    /// The line of a start that finds the evidence; none if not halted.
    pub fn log_start(&self) {
        if let Some(evidence) = self.evidence() {
            self.log(STARTING_HALTED, &evidence);
        }
    }

    /// The line of a node that is still halted.
    pub fn log_reminder(&self) {
        if let Some(evidence) = self.evidence() {
            self.log(HALTED, &evidence);
        }
    }

    fn log(&self, line: &str, evidence: &HaltEvidence) {
        tracing::error!(
            target: "n42::profile1",
            ?evidence,
            file = ?self.path,
            "{line}{}. {HALT_ADVICE}{}",
            evidence.reason.text(),
            if evidence.reason.is_final() { FINAL_ADVICE } else { "" }
        );
    }

    /// Whether the evidence is held and its file is not written yet.
    pub fn is_unwritten(&self) -> bool {
        self.unwritten.load(Ordering::SeqCst)
    }

    fn publish(&self) {
        metrics::gauge!("n42_profile1_halted").set(if self.is_halted() { 1.0 } else { 0.0 });
    }
}

/// What of a halt could not be written.
#[derive(Debug)]
enum Unwritten {
    /// One of the halt's own files: a restart may not be halted.
    Files(std::io::Error),
    /// Only its line in the note of the first start.
    Note(std::io::Error),
}

impl From<std::io::Error> for Unwritten {
    fn from(error: std::io::Error) -> Self {
        Self::Files(error)
    }
}

impl Unwritten {
    /// `files` is the line where one of the halt's own files is missing.
    fn log(&self, path: &Path, files: &str) {
        match self {
            Self::Files(error) => {
                tracing::error!(target: "n42::profile1", %error, file = %path.display(), "{files}")
            }
            Self::Note(error) => {
                tracing::error!(target: "n42::profile1", %error, file = %path.display(), "the halt's files are written, so a restart is halted; only {} does not have the halt yet", crate::first_start::FIRST_START_FILE)
            }
        }
    }
}

/// Writes the files of the evidence that are not there. One that cannot be read stays as
/// it is. Returns whether anything was written.
fn write_all(path: &Path, evidence: &HaltEvidence) -> Result<bool, Unwritten> {
    let mut written = false;
    // The note keeps it also when people have ended the halt. Its failure is told after the
    // files are written.
    let noted = path.parent().map_or(Ok(()), |dir| {
        let what = format!("halt at view {}: {}", evidence.view, evidence.reason.text());
        crate::first_start::add_halt(dir, &what)
    });
    // The second copy first: with it alone the halt is final too.
    if evidence.reason.is_final() {
        let copy = path.with_file_name(FINAL_HALT_FILE);
        if !copy.try_exists()? {
            write_synced(&copy, evidence)?;
            written = true;
        }
    }
    if !path.try_exists()? {
        write_synced(path, evidence)?;
        written = true;
    }
    noted.map(|()| written).map_err(Unwritten::Note)
}

fn write_synced(path: &Path, evidence: &HaltEvidence) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(evidence).map_err(std::io::Error::other)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Committed blocks by height, to recognise a conflicting commit.
#[derive(Debug, Default)]
pub struct CommittedHeights {
    by_number: std::collections::BTreeMap<u64, B256>,
}

/// How many committed heights are remembered.
const HEIGHTS_KEPT: usize = 4096;

impl CommittedHeights {
    /// Whether this node committed `hash`.
    pub fn holds(&self, hash: &B256) -> bool {
        self.by_number.values().any(|known| known == hash)
    }

    /// Records a block this node committed before it started. Conflicts are
    /// judged by [`Self::commit`] only.
    pub fn seed(&mut self, number: u64, hash: B256) {
        self.by_number.entry(number).or_insert(hash);
    }

    /// Records `hash` committed at `number` with parent `parent`. Returns the
    /// conflicting block this node committed before: another hash at the
    /// same height, or a parent height whose committed block is not
    /// `parent`.
    pub fn commit(&mut self, number: u64, hash: B256, parent: B256) -> Option<(u64, B256)> {
        if let Some(known) = self.by_number.get(&number)
            && *known != hash
        {
            return Some((number, *known));
        }
        if let Some(parent_number) = number.checked_sub(1)
            && let Some(known) = self.by_number.get(&parent_number)
            && *known != parent
        {
            return Some((parent_number, *known));
        }
        self.by_number.insert(number, hash);
        while self.by_number.len() > HEIGHTS_KEPT {
            self.by_number.pop_first();
        }
        None
    }
}

/// The E12 verdict on a committed block: `Some` reason to halt, else `None`.
///
/// `carried` is what the block carries, `own_parent` this node's result for
/// its parent (`None` if this node has not executed the parent yet: the
/// import's own check decides then), `refused` the mismatch the import
/// recorded for the block, if any; `unexecutable` any other refusal of it.
pub fn committed_block_verdict(
    block: B256,
    parent: B256,
    carried: Option<n42_consensus::ExecutedFields>,
    own_parent: Option<n42_consensus::ExecutedFields>,
    refused: Option<n42_consensus::CarriedMismatch>,
    unexecutable: Option<String>,
) -> Option<HaltReason> {
    let to_json = |fields: &n42_consensus::ExecutedFields| {
        serde_json::json!({
            "stateRoot": fields.state_root,
            "receiptsRoot": fields.receipts_root,
            "logsBloom": fields.logs_bloom,
            "gasUsed": fields.gas_used,
            "requestsHash": fields.requests_hash,
        })
    };
    if let Some(refused) = refused {
        return Some(HaltReason::CarriedFields {
            block,
            parent: refused.parent,
            field: refused.field.to_owned(),
            carried: to_json(&refused.carried),
            own: to_json(&refused.expected),
        });
    }
    let unexecutable = unexecutable.map(|error| HaltReason::Unexecutable { block, error });
    let (Some(carried), Some(own)) = (carried, own_parent) else {
        return unexecutable;
    };
    let Some(field) = carried.first_difference(&own) else {
        return unexecutable;
    };
    Some(HaltReason::CarriedFields {
        block,
        parent,
        field: field.to_owned(),
        carried: to_json(&carried),
        own: to_json(&own),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_consensus::ExecutedFields;

    fn fields(byte: u8) -> ExecutedFields {
        ExecutedFields {
            state_root: B256::repeat_byte(byte),
            receipts_root: B256::repeat_byte(byte ^ 0x10),
            logs_bloom: Default::default(),
            gas_used: u64::from(byte),
            requests_hash: B256::repeat_byte(0x55),
        }
    }

    fn evidence(byte: u8) -> HaltEvidence {
        HaltEvidence {
            reason: HaltReason::ConflictingCommit {
                number: 7,
                committed: B256::repeat_byte(byte),
                conflicting: B256::repeat_byte(byte + 1),
            },
            view: 9,
            commit_qc: None,
            at_unix_ms: 1,
        }
    }

    #[test]
    fn a_trip_is_durable_as_long_as_its_file_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let halt = Halt::open(dir.path()).unwrap();
        assert!(!halt.is_halted());
        halt.trip(evidence(1));
        // The first evidence is kept.
        halt.trip(evidence(5));
        assert_eq!(halt.evidence(), Some(evidence(1)));
        // A restart starts halted with the same evidence.
        let reopened = Halt::open(dir.path()).unwrap();
        assert_eq!(reopened.evidence(), Some(evidence(1)));
        // Without its files the next start is not halted.
        for file in [HALT_FILE, FINAL_HALT_FILE] {
            std::fs::rename(dir.path().join(file), dir.path().join("kept.json")).unwrap();
        }
        assert!(!Halt::open(dir.path()).unwrap().is_halted());
    }

    /// A missing note is told apart from a missing file of the halt.
    #[test]
    fn a_missing_note_is_no_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        crate::first_start::begin(
            dir.path(),
            B256::ZERO,
            &[1; 48],
            crate::first_start::FirstStart::New {},
            "test",
        )
        .unwrap();
        let path = dir.path().join(HALT_FILE);
        let block = |name: &str| std::fs::create_dir(dir.path().join(name)).unwrap();
        block("first_start.json.tmp");
        block(&format!("{HALT_FILE}.tmp"));
        assert!(matches!(
            write_all(&path, &evidence(1)),
            Err(Unwritten::Files(_))
        ));
        std::fs::remove_dir(dir.path().join(format!("{HALT_FILE}.tmp"))).unwrap();
        assert!(matches!(
            write_all(&path, &evidence(1)),
            Err(Unwritten::Note(_))
        ));
        assert!(Halt::open(dir.path()).unwrap().is_halted());
    }

    /// The evidence file cannot be written when the halt trips: the node is
    /// halted, the write is tried again, and then a restart is halted too.
    #[test]
    fn evidence_that_could_not_be_written_is_written_later() {
        let dir = tempfile::tempdir().unwrap();
        let halt = Halt::open(dir.path()).unwrap();
        assert!(halt.ensure_written(), "nothing to write");
        let blockers = [HALT_FILE, FINAL_HALT_FILE].map(|file| dir.path().join(format!("{file}.tmp")));
        for blocker in &blockers {
            std::fs::create_dir(blocker).unwrap();
        }
        halt.trip(evidence(1));
        assert!(halt.is_halted());
        assert!(!halt.ensure_written());
        assert!(!Halt::open(dir.path()).unwrap().is_halted());
        for blocker in &blockers {
            assert!(!halt.ensure_written());
            std::fs::remove_dir(blocker).unwrap();
        }
        assert!(halt.ensure_written());
        assert_eq!(
            Halt::open(dir.path()).unwrap().evidence(),
            Some(evidence(1))
        );
    }

    /// A halt that is final needs both files gone, and each one brings the other back. The
    /// first evidence stays.
    #[test]
    fn a_final_halt_outlives_its_first_file() {
        let dir = tempfile::tempdir().unwrap();
        Halt::open(dir.path()).unwrap().trip(evidence(1));
        for file in [HALT_FILE, FINAL_HALT_FILE] {
            std::fs::remove_file(dir.path().join(file)).unwrap();
            let halt = Halt::open(dir.path()).unwrap();
            assert_eq!(halt.evidence(), Some(evidence(1)), "{file}");
            assert!(dir.path().join(file).exists());
        }
    }

    /// While the first write runs a restart would not be halted yet: the evidence counts as
    /// unwritten from before the write until it is through.
    #[test]
    #[cfg(unix)]
    fn evidence_counts_as_unwritten_while_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let halt = std::sync::Arc::new(Halt::open(dir.path()).unwrap());
        // Opening a pipe for writing waits for a reader.
        let pipe = dir.path().join(format!("{FINAL_HALT_FILE}.tmp"));
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let writer = std::thread::spawn({
            let halt = halt.clone();
            move || halt.trip(evidence(1))
        });
        let mut seen = false;
        for _ in 0..100 {
            seen |= halt.is_unwritten();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let writing = !writer.is_finished();
        drop(std::fs::read(&pipe));
        writer.join().unwrap();
        assert!(writing && seen);
        // A pipe cannot be synced, so that write failed; the next one goes through.
        assert!(halt.is_unwritten());
        std::fs::remove_file(&pipe).unwrap();
        assert!(halt.ensure_written() && !halt.is_unwritten());

        let dir = tempfile::tempdir().unwrap();
        let halt = Halt::open(dir.path()).unwrap();
        halt.trip(evidence(1));
        assert!(!halt.is_unwritten(), "written at once");
    }

    #[test]
    fn unreadable_evidence_still_halts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(HALT_FILE), b"{not json").unwrap();
        assert!(Halt::open(dir.path()).unwrap().is_halted());
    }

    /// With one of the two files damaged the other one says which halt it was. The damaged
    /// one stays as it is.
    #[test]
    fn a_damaged_file_beside_a_whole_one() {
        for file in [HALT_FILE, FINAL_HALT_FILE] {
            let dir = tempfile::tempdir().unwrap();
            Halt::open(dir.path()).unwrap().trip(evidence(1));
            let damaged = dir.path().join(file);
            std::fs::write(&damaged, b"{not json").unwrap();
            let halt = Halt::open(dir.path()).unwrap();
            assert_eq!(halt.evidence(), Some(evidence(1)), "{file}");
            assert_eq!(std::fs::read(damaged).unwrap(), b"{not json");
        }
    }

    #[test]
    fn committed_block_verdicts() {
        let (block, parent) = (B256::repeat_byte(0xb), B256::repeat_byte(0xa));
        // Carried = own result: no halt.
        assert_eq!(committed_block_verdict(block, parent, Some(fields(1)), Some(fields(1)), None, None), None);
        // Parent not executed here yet: the import decides.
        assert_eq!(committed_block_verdict(block, parent, Some(fields(1)), None, None, None), None);
        // Any field differs: halt with both values.
        let mut wrong = fields(1);
        wrong.gas_used += 1;
        match committed_block_verdict(block, parent, Some(wrong), Some(fields(1)), None, None) {
            Some(HaltReason::CarriedFields { field, .. }) => assert_eq!(field, "gasUsed"),
            other => panic!("{other:?}"),
        }
        // The import refused it: halt with the import's evidence.
        let refused = n42_consensus::CarriedMismatch {
            parent,
            field: "stateRoot",
            carried: fields(2),
            expected: fields(1),
        };
        match committed_block_verdict(block, parent, None, None, Some(refused), None) {
            Some(HaltReason::CarriedFields { field, parent: p, .. }) => {
                assert_eq!((field.as_str(), p), ("stateRoot", parent))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn conflicting_commits() {
        let h = |b: u8| B256::repeat_byte(b);
        let mut heights = CommittedHeights::default();
        assert_eq!(heights.commit(1, h(1), h(0)), None);
        assert_eq!(heights.commit(2, h(2), h(1)), None);
        // The same commit again is not a conflict.
        assert_eq!(heights.commit(2, h(2), h(1)), None);
        // Another block at height 2.
        assert_eq!(heights.commit(2, h(9), h(1)), Some((2, h(2))));
        // A block at 3 whose parent is not the committed 2.
        assert_eq!(heights.commit(3, h(3), h(8)), Some((2, h(2))));
        assert_eq!(heights.commit(3, h(3), h(2)), None);
    }
}
