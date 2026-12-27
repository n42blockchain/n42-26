//! `view_entry.bin`: the v1.4 entry record (devlog-223 section 10).
//!
//! The file sits beside `vote_log.bin` and holds the certificate the node
//! entered its view by. The pin (1e35881, 2d323a1) never opens it, so the
//! pin's journals (`vote_log.bin` at exactly 8/16/24/32 bytes, the
//! `blocks.journal` frames, the snapshot JSON) keep their formats. One
//! exception: a start that may sign makes `vote_log.bin` 40 bytes, with a marker
//! behind the four fields (devlog-308). There is no way back for the directory.
//!
//! Format: two fixed slots, A at offset 0 and B at [`SLOT_SIZE`]. A slot
//! holds
//!
//! ```text
//! magic "N42V" | version u8 | seq u64 LE | len u32 LE | cert_kind u8 | cert[len] | blake3(all before)
//! ```
//!
//! A write goes to the slot that does not hold the best record, with
//! `seq + 1`, then fdatasync; the first write of a process also fsyncs the
//! directory (which covers the file's creation). There is no rename. At
//! start the valid slot with the highest seq wins. A damaged slot (torn, bad
//! checksum, bad magic, unknown version, oversize, undecodable certificate)
//! is ignored, and a damaged or unreadable file reads as absent: it never
//! refuses the start. Bytes after a slot's checksum are ignored.

use n42_consensus::{EntryCertificate, JoinCertificate};
use n42_primitives::BlsSignature;
use n42_primitives::consensus::{QuorumCertificate, TimeoutCertificate};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Slot magic.
pub const VIEW_ENTRY_MAGIC: &[u8; 4] = b"N42V";
/// Slot format version.
pub const VIEW_ENTRY_VERSION: u8 = 1;
/// Largest certificate a slot holds (the V14-1 JC response cap).
pub const ENTRY_CERT_CAP: usize = 16_636;
/// magic, version, seq, len, cert_kind.
pub const SLOT_HEADER: usize = 4 + 1 + 8 + 4 + 1;
/// blake3 over the header and the certificate.
pub const SLOT_CHECKSUM: usize = 32;
/// Fixed slot size: slot B starts here.
pub const SLOT_SIZE: usize = SLOT_HEADER + ENTRY_CERT_CAP + SLOT_CHECKSUM;

/// Path of the entry record beside the vote log.
pub fn view_entry_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name("view_entry.bin")
}

// ── I/O seam ────────────────────────────────────────────────────────────────

/// The journal file an operation touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalFile {
    VoteLog,
    /// The temporary file that becomes the vote log by a rename.
    NewVoteLog,
    ViewEntry,
    /// The AM35 block journal, `blocks.journal`.
    Blocks,
}

/// One durable-write syscall, as recorded by [`RecordingIo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalOp {
    /// `pwrite` of `bytes` at `offset`.
    Write {
        file: JournalFile,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// fdatasync of the file.
    SyncData(JournalFile),
    /// The temporary file takes the place of the file.
    Rename(JournalFile),
    /// fsync of the file's directory.
    SyncDir(JournalFile),
}

/// The write and sync calls of the vote log and the entry record. Tests
/// replace it to record the syscall order and to inject a crash.
pub trait JournalIo: Send + Sync + std::fmt::Debug {
    fn write_at(
        &self,
        file: JournalFile,
        handle: &mut File,
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        let _ = file;
        handle.seek(SeekFrom::Start(offset))?;
        handle.write_all(bytes)
    }

    fn sync_data(&self, file: JournalFile, handle: &File) -> io::Result<()> {
        let _ = file;
        handle.sync_data()
    }

    fn rename(&self, file: JournalFile, tmp: &Path, path: &Path) -> io::Result<()> {
        let _ = file;
        std::fs::rename(tmp, path)
    }

    fn sync_dir(&self, file: JournalFile, path: &Path) -> io::Result<()> {
        let _ = file;
        n42_jmt::snapshot::sync_parent_directory(path)
    }
}

impl JournalOp {
    /// The watermark a vote-log write stores (`None` for anything else).
    pub fn watermark(&self) -> Option<(u64, u64)> {
        match self {
            Self::Write {
                file: JournalFile::VoteLog,
                offset,
                bytes,
            } => <[u8; 8]>::try_from(bytes.as_slice())
                .ok()
                .map(|value| (*offset, u64::from_le_bytes(value))),
            _ => None,
        }
    }

    /// The certificate an entry-record write stores (`None` for anything
    /// else, or a write that does not decode).
    pub fn entry(&self) -> Option<EntryCertificate> {
        match self {
            Self::Write {
                file: JournalFile::ViewEntry,
                bytes,
                ..
            } => match decode_slot(bytes) {
                SlotState::Valid { cert, .. } => Some(*cert),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The operating system's calls.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsJournalIo;

impl JournalIo for OsJournalIo {}

/// Records every operation in order and, once `crash_after` operations have
/// run, fails every later one without applying it (a crash: what reached
/// the disk stays, nothing else does). With `tear` the first refused write
/// still lands its first half, as a torn write would.
#[derive(Debug, Default)]
pub struct RecordingIo {
    ops: Mutex<Vec<JournalOp>>,
    crash_after: Mutex<Option<usize>>,
    tear: bool,
}

impl RecordingIo {
    /// Records without crashing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Crashes after `ops` operations; `tear` lands half of the first
    /// refused write.
    pub fn crashing_after(ops: usize, tear: bool) -> Self {
        Self {
            ops: Mutex::new(Vec::new()),
            crash_after: Mutex::new(Some(ops)),
            tear,
        }
    }

    /// The operations applied so far, in order.
    pub fn ops(&self) -> Vec<JournalOp> {
        self.ops.lock().map(|ops| ops.clone()).unwrap_or_default()
    }

    /// Whether the crash point was reached.
    pub fn crashed(&self) -> bool {
        let applied = self.ops.lock().map(|ops| ops.len()).unwrap_or(0);
        self.crash_after
            .lock()
            .map(|limit| limit.is_some_and(|limit| applied >= limit))
            .unwrap_or(false)
    }

    /// `Ok(true)`: apply and record; `Ok(false)`: the first refused
    /// operation (a crash); `Err`: refused after the crash.
    fn admit(&self, op: JournalOp) -> io::Result<bool> {
        let mut ops = self
            .ops
            .lock()
            .map_err(|_| io::Error::other("recording poisoned"))?;
        let limit = *self
            .crash_after
            .lock()
            .map_err(|_| io::Error::other("recording poisoned"))?;
        match limit {
            Some(limit) if ops.len() >= limit => Ok(false),
            _ => {
                ops.push(op);
                Ok(true)
            }
        }
    }

    fn crash() -> io::Error {
        io::Error::other("injected crash")
    }
}

impl JournalIo for RecordingIo {
    fn write_at(
        &self,
        file: JournalFile,
        handle: &mut File,
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        let op = JournalOp::Write {
            file,
            offset,
            bytes: bytes.to_vec(),
        };
        if self.admit(op)? {
            return OsJournalIo.write_at(file, handle, offset, bytes);
        }
        if self.tear {
            OsJournalIo.write_at(file, handle, offset, &bytes[..bytes.len() / 2])?;
        }
        Err(Self::crash())
    }

    fn sync_data(&self, file: JournalFile, handle: &File) -> io::Result<()> {
        if self.admit(JournalOp::SyncData(file))? {
            return OsJournalIo.sync_data(file, handle);
        }
        Err(Self::crash())
    }

    fn rename(&self, file: JournalFile, tmp: &Path, path: &Path) -> io::Result<()> {
        if self.admit(JournalOp::Rename(file))? {
            return OsJournalIo.rename(file, tmp, path);
        }
        Err(Self::crash())
    }

    fn sync_dir(&self, file: JournalFile, path: &Path) -> io::Result<()> {
        if self.admit(JournalOp::SyncDir(file))? {
            return OsJournalIo.sync_dir(file, path);
        }
        Err(Self::crash())
    }
}

// ── Certificate encoding ────────────────────────────────────────────────────

/// Encodes a certificate as the slot's `cert` bytes: bincode for a QC or a
/// TC (as `locked_qc.bin` stores the lock), and for a JC
/// `u32 count | count × (u32 signer, u64 view) | 96-byte aggregate`.
pub fn encode_entry_certificate(cert: &EntryCertificate) -> io::Result<Vec<u8>> {
    let encoded = match cert {
        EntryCertificate::Qc(qc) => bincode::serialize(qc).map_err(io::Error::other)?,
        EntryCertificate::Tc(tc) => bincode::serialize(tc).map_err(io::Error::other)?,
        EntryCertificate::Jc(jc) => {
            let mut out = Vec::with_capacity(4 + jc.entries.len() * 12 + 96);
            let count = u32::try_from(jc.entries.len()).map_err(io::Error::other)?;
            out.extend_from_slice(&count.to_le_bytes());
            for (signer, view) in &jc.entries {
                out.extend_from_slice(&signer.to_le_bytes());
                out.extend_from_slice(&view.to_le_bytes());
            }
            out.extend_from_slice(&jc.aggregate_signature.to_bytes());
            out
        }
    };
    if encoded.len() > ENTRY_CERT_CAP {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "entry certificate of {} bytes exceeds the {ENTRY_CERT_CAP}-byte slot",
                encoded.len()
            ),
        ));
    }
    Ok(encoded)
}

fn decode_entry_certificate(kind: u8, bytes: &[u8]) -> Result<EntryCertificate, String> {
    match kind {
        n42_consensus::protocol::view_entry::ENTRY_KIND_QC => {
            bincode::deserialize::<QuorumCertificate>(bytes)
                .map(EntryCertificate::Qc)
                .map_err(|e| format!("QC: {e}"))
        }
        n42_consensus::protocol::view_entry::ENTRY_KIND_TC => {
            bincode::deserialize::<TimeoutCertificate>(bytes)
                .map(|tc| EntryCertificate::Tc(Box::new(tc)))
                .map_err(|e| format!("TC: {e}"))
        }
        n42_consensus::protocol::view_entry::ENTRY_KIND_JC => {
            let (count, rest) = bytes.split_first_chunk::<4>().ok_or("JC: no entry count")?;
            let count = u32::from_le_bytes(*count) as usize;
            if count == 0 || rest.len() != count * 12 + 96 {
                return Err(format!("JC: {count} entries in {} bytes", rest.len()));
            }
            let (entries, signature) = rest.split_at(count * 12);
            let entries = entries
                .as_chunks::<12>()
                .0
                .iter()
                .map(|chunk| {
                    let (signer, view) = chunk.split_at(4);
                    (
                        u32::from_le_bytes(signer.try_into().unwrap_or_default()),
                        u64::from_le_bytes(view.try_into().unwrap_or_default()),
                    )
                })
                .collect();
            let signature: [u8; 96] = signature.try_into().map_err(|_| "JC: signature")?;
            let aggregate_signature =
                BlsSignature::from_bytes(&signature).map_err(|e| format!("JC: {e}"))?;
            Ok(EntryCertificate::Jc(JoinCertificate {
                entries,
                aggregate_signature,
            }))
        }
        other => Err(format!("unknown cert_kind {other}")),
    }
}

/// One slot's bytes for `cert` under `seq`.
pub fn encode_slot(seq: u64, cert: &EntryCertificate) -> io::Result<Vec<u8>> {
    let encoded = encode_entry_certificate(cert)?;
    let mut out = Vec::with_capacity(SLOT_HEADER + encoded.len() + SLOT_CHECKSUM);
    out.extend_from_slice(VIEW_ENTRY_MAGIC);
    out.push(VIEW_ENTRY_VERSION);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    out.push(cert.kind());
    out.extend_from_slice(&encoded);
    let checksum = blake3::hash(&out);
    out.extend_from_slice(checksum.as_bytes());
    Ok(out)
}

// ── Load ────────────────────────────────────────────────────────────────────

/// What one slot holds.
#[derive(Debug, Clone)]
pub enum SlotState {
    /// Never written (beyond the end of the file, or all zero).
    Empty,
    /// A valid record.
    Valid {
        seq: u64,
        cert: Box<EntryCertificate>,
    },
    /// Ignored, with the reason.
    Damaged(&'static str),
}

/// Decodes one slot's bytes.
pub fn decode_slot(bytes: &[u8]) -> SlotState {
    if bytes.iter().take(SLOT_HEADER).all(|b| *b == 0) {
        return SlotState::Empty;
    }
    if bytes.len() < SLOT_HEADER {
        return SlotState::Damaged("torn header");
    }
    if &bytes[..4] != VIEW_ENTRY_MAGIC {
        return SlotState::Damaged("bad magic");
    }
    if bytes[4] != VIEW_ENTRY_VERSION {
        return SlotState::Damaged("unknown version");
    }
    let seq = u64::from_le_bytes(bytes[5..13].try_into().unwrap_or_default());
    let len = u32::from_le_bytes(bytes[13..17].try_into().unwrap_or_default()) as usize;
    let kind = bytes[17];
    if len > ENTRY_CERT_CAP {
        return SlotState::Damaged("oversize");
    }
    let end = SLOT_HEADER + len;
    if bytes.len() < end + SLOT_CHECKSUM {
        return SlotState::Damaged("torn record");
    }
    if blake3::hash(&bytes[..end]).as_bytes()[..] != bytes[end..end + SLOT_CHECKSUM] {
        return SlotState::Damaged("checksum mismatch");
    }
    match decode_entry_certificate(kind, &bytes[SLOT_HEADER..end]) {
        Ok(cert) => SlotState::Valid {
            seq,
            cert: Box::new(cert),
        },
        Err(_) => SlotState::Damaged("undecodable certificate"),
    }
}

/// The entry record read at start.
#[derive(Debug, Clone)]
pub struct ViewEntryLoad {
    /// The best valid record: `(slot, seq, certificate)`.
    pub best: Option<(usize, u64, EntryCertificate)>,
    /// Slots A and B.
    pub slots: [SlotState; 2],
    /// Whether the file exists.
    pub present: bool,
    /// A read error; the record then reads as absent.
    pub read_error: Option<String>,
}

impl ViewEntryLoad {
    /// The certificate of the best record.
    pub fn certificate(&self) -> Option<EntryCertificate> {
        self.best.as_ref().map(|(_, _, cert)| cert.clone())
    }
}

/// Reads `view_entry.bin` beside `vote_log_path`. Never fails: a missing,
/// unreadable or damaged file reads as absent.
pub fn load_view_entry(vote_log_path: &Path) -> ViewEntryLoad {
    let path = view_entry_path(vote_log_path);
    let mut load = ViewEntryLoad {
        best: None,
        slots: [SlotState::Empty, SlotState::Empty],
        present: false,
        read_error: None,
    };
    let bytes = match File::open(&path) {
        Ok(file) => {
            load.present = true;
            let mut bytes = Vec::new();
            if let Err(e) = file.take(2 * SLOT_SIZE as u64).read_to_end(&mut bytes) {
                load.read_error = Some(e.to_string());
                return load;
            }
            bytes
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return load,
        Err(e) => {
            load.present = true;
            load.read_error = Some(e.to_string());
            return load;
        }
    };
    for (index, slot) in load.slots.iter_mut().enumerate() {
        let start = (index * SLOT_SIZE).min(bytes.len());
        let end = ((index + 1) * SLOT_SIZE).min(bytes.len());
        *slot = decode_slot(&bytes[start..end]);
    }
    load.best = load
        .slots
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| match slot {
            SlotState::Valid { seq, cert } => Some((index, *seq, cert.as_ref().clone())),
            _ => None,
        })
        .max_by_key(|(_, seq, _)| *seq);
    load
}

/// Start: reads the entry record beside `vote_log_path` and classifies the
/// journals on `engine` (already holding its recovered lock, committed QC
/// and vote watermarks, including the E7a timeout floor). `journal` is the
/// AM43 classification of the vote log.
pub fn restore_view_entry(
    engine: &mut n42_consensus::ConsensusEngine,
    vote_log_path: &Path,
    journal: crate::persistence::JournalState,
) -> (n42_consensus::ViewEntryStart, ViewEntryLoad) {
    let load = load_view_entry(vote_log_path);
    let start = engine.restore_view_entry(
        load.certificate(),
        matches!(journal, crate::persistence::JournalState::Present(_)),
    );
    (start, load)
}

// ── Write ───────────────────────────────────────────────────────────────────

/// Writes the entry record (A/B slots, no rename).
#[derive(Debug)]
pub struct ViewEntryWriter {
    path: PathBuf,
    file: Option<File>,
    /// seq of the best record on disk (0: none).
    seq: u64,
    /// The slot the next record goes to.
    next_slot: usize,
    /// The directory was fsynced by this process.
    dir_synced: bool,
}

impl ViewEntryWriter {
    /// A writer for the record beside `vote_log_path`, continuing after the
    /// best record on disk. The file is created on the first write.
    pub fn new(vote_log_path: &Path) -> Self {
        let load = load_view_entry(vote_log_path);
        let (seq, next_slot) = match &load.best {
            Some((slot, seq, _)) => (*seq, 1 - *slot),
            // No valid slot: start over in A; a damaged B stays ignored.
            None => (0, 0),
        };
        Self {
            path: view_entry_path(vote_log_path),
            file: None,
            seq,
            next_slot,
            dir_synced: false,
        }
    }

    /// Writes `cert` with `seq + 1` to the free slot and fdatasyncs it; the
    /// first write of this process also fsyncs the directory. On an error
    /// nothing advances: the next call rewrites the same slot.
    pub fn write(&mut self, io: &dyn JournalIo, cert: &EntryCertificate) -> io::Result<()> {
        let seq = self.seq.saturating_add(1);
        let bytes = encode_slot(seq, cert)?;
        if self.file.is_none() {
            self.file = Some(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&self.path)?,
            );
        }
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("view entry file not open"));
        };
        let offset = (self.next_slot * SLOT_SIZE) as u64;
        io.write_at(JournalFile::ViewEntry, file, offset, &bytes)?;
        io.sync_data(JournalFile::ViewEntry, file)?;
        if !self.dir_synced {
            io.sync_dir(JournalFile::ViewEntry, &self.path)?;
            self.dir_synced = true;
        }
        self.seq = seq;
        self.next_slot = 1 - self.next_slot;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::QuorumCertificate;

    fn qc(view: u64) -> EntryCertificate {
        let mut qc = QuorumCertificate::genesis();
        qc.view = view;
        EntryCertificate::Qc(qc)
    }

    fn view_of(cert: &EntryCertificate) -> u64 {
        match cert {
            EntryCertificate::Qc(qc) => qc.view,
            EntryCertificate::Tc(tc) => tc.view,
            EntryCertificate::Jc(jc) => jc.enter(),
        }
    }

    fn best_view(vote_log: &Path) -> Option<u64> {
        load_view_entry(vote_log).certificate().map(|c| view_of(&c))
    }

    #[test]
    fn slots_alternate_and_the_highest_seq_wins() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        assert!(!load_view_entry(&vote_log).present);
        let mut writer = ViewEntryWriter::new(&vote_log);
        for view in 1..=5u64 {
            writer.write(&OsJournalIo, &qc(view)).unwrap();
            let load = load_view_entry(&vote_log);
            let (slot, seq, _) = load.best.clone().unwrap();
            assert_eq!(seq, view);
            assert_eq!(slot, ((view - 1) % 2) as usize, "A, B, A, ...");
            assert_eq!(best_view(&vote_log), Some(view));
        }
        // A new writer continues after the best record.
        let mut writer = ViewEntryWriter::new(&vote_log);
        writer.write(&OsJournalIo, &qc(9)).unwrap();
        let load = load_view_entry(&vote_log);
        assert_eq!(load.best.as_ref().map(|b| (b.0, b.1)), Some((1, 6)));
        assert!(matches!(load.slots[0], SlotState::Valid { seq: 5, .. }));
    }

    #[test]
    fn every_kind_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let sk = BlsSecretKey::key_gen(&[7u8; 32]).unwrap();
        let sig = sk.sign(b"timeout");
        let jc = EntryCertificate::Jc(JoinCertificate {
            entries: vec![(0, 12), (2, 12)],
            aggregate_signature: sig.clone(),
        });
        let tc = EntryCertificate::Tc(Box::new(TimeoutCertificate {
            view: 30,
            aggregate_signature: sig,
            signers: bitvec::bitvec![u8, bitvec::order::Msb0; 1, 1, 1, 0],
            high_qc: QuorumCertificate::genesis(),
        }));
        let mut writer = ViewEntryWriter::new(&vote_log);
        for cert in [qc(4), tc, jc] {
            writer.write(&OsJournalIo, &cert).unwrap();
            let loaded = load_view_entry(&vote_log).certificate().unwrap();
            assert_eq!(loaded.kind(), cert.kind());
            assert_eq!(
                encode_entry_certificate(&loaded).unwrap(),
                encode_entry_certificate(&cert).unwrap()
            );
        }
    }

    /// Each damaged-slot case is ignored and the other slot wins; with both
    /// slots damaged the record reads as absent. Nothing ever refuses.
    #[test]
    fn damaged_slots_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let path = view_entry_path(&vote_log);
        let mut writer = ViewEntryWriter::new(&vote_log);
        writer.write(&OsJournalIo, &qc(10)).unwrap(); // A, seq 1
        writer.write(&OsJournalIo, &qc(11)).unwrap(); // B, seq 2
        let pristine = std::fs::read(&path).unwrap();
        let b = SLOT_SIZE;
        let b_len = SLOT_HEADER + encode_entry_certificate(&qc(11)).unwrap().len() + SLOT_CHECKSUM;
        type Damage = Box<dyn Fn(&mut Vec<u8>)>;
        let cases: Vec<(&str, &str, Damage)> = vec![
            (
                "torn header",
                "torn header",
                Box::new(move |f| f.truncate(b + 10)),
            ),
            (
                "torn record",
                "torn record",
                Box::new(move |f| f.truncate(b + b_len - 1)),
            ),
            (
                "bad checksum",
                "checksum mismatch",
                Box::new(move |f| f[b + SLOT_HEADER + 3] ^= 0x40),
            ),
            ("bad magic", "bad magic", Box::new(move |f| f[b] = b'X')),
            (
                "unknown version",
                "unknown version",
                Box::new(move |f| f[b + 4] = 2),
            ),
            (
                "oversize",
                "oversize",
                Box::new(move |f| {
                    f[b + 13..b + 17].copy_from_slice(&((ENTRY_CERT_CAP + 1) as u32).to_le_bytes())
                }),
            ),
        ];
        for (name, reason, damage) in cases {
            let mut bytes = pristine.clone();
            damage(&mut bytes);
            std::fs::write(&path, &bytes).unwrap();
            let load = load_view_entry(&vote_log);
            assert!(
                matches!(load.slots[1], SlotState::Damaged(r) if r == reason),
                "{name}: {:?}",
                load.slots[1]
            );
            assert_eq!(best_view(&vote_log), Some(10), "{name}: slot A wins");
            // The next write replaces the damaged slot B, never A.
            let mut writer = ViewEntryWriter::new(&vote_log);
            writer.write(&OsJournalIo, &qc(12)).unwrap();
            let load = load_view_entry(&vote_log);
            assert_eq!(
                load.best.as_ref().map(|b| (b.0, b.1)),
                Some((1, 2)),
                "{name}"
            );
            assert!(
                matches!(load.slots[0], SlotState::Valid { seq: 1, .. }),
                "{name}"
            );
        }
        // Both slots damaged, or garbage: absent.
        let mut bytes = pristine.clone();
        bytes[0] = b'X';
        bytes[b] = b'X';
        std::fs::write(&path, &bytes).unwrap();
        assert!(load_view_entry(&vote_log).best.is_none());
        std::fs::write(&path, b"garbage").unwrap();
        assert!(load_view_entry(&vote_log).best.is_none());
        std::fs::write(&path, b"").unwrap();
        assert!(load_view_entry(&vote_log).best.is_none());
        // Bytes after the checksum are ignored.
        let mut bytes = pristine.clone();
        bytes.resize(2 * SLOT_SIZE, 0xAB);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(best_view(&vote_log), Some(11));
        // A directory in its place is unreadable: absent, not an error.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let load = load_view_entry(&vote_log);
        assert!(load.best.is_none() && load.read_error.is_some());
    }

    /// A crash in the middle of a write (torn, or before its fdatasync)
    /// leaves the previous record in the other slot.
    #[test]
    fn a_torn_write_keeps_the_previous_record() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let mut writer = ViewEntryWriter::new(&vote_log);
        writer.write(&OsJournalIo, &qc(20)).unwrap();
        writer.write(&OsJournalIo, &qc(21)).unwrap();
        let io = RecordingIo::crashing_after(0, true);
        let mut writer = ViewEntryWriter::new(&vote_log);
        assert!(writer.write(&io, &qc(22)).is_err());
        assert_eq!(best_view(&vote_log), Some(21));
        // The writer did not advance: the retry goes to the same slot.
        writer.write(&OsJournalIo, &qc(22)).unwrap();
        assert_eq!(best_view(&vote_log), Some(22));
        let load = load_view_entry(&vote_log);
        assert!(matches!(load.slots[1], SlotState::Valid { seq: 2, .. }));
    }

    #[test]
    fn the_first_write_syncs_data_then_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let io = RecordingIo::new();
        let mut writer = ViewEntryWriter::new(&vote_log);
        writer.write(&io, &qc(1)).unwrap();
        writer.write(&io, &qc(2)).unwrap();
        let ops = io.ops();
        assert!(
            matches!(
                ops.as_slice(),
                [
                    JournalOp::Write { file: JournalFile::ViewEntry, offset: 0, .. },
                    JournalOp::SyncData(JournalFile::ViewEntry),
                    JournalOp::SyncDir(JournalFile::ViewEntry),
                    JournalOp::Write { file: JournalFile::ViewEntry, offset, .. },
                    JournalOp::SyncData(JournalFile::ViewEntry),
                ] if *offset == SLOT_SIZE as u64
            ),
            "{ops:?}"
        );
    }

    #[test]
    fn an_oversize_certificate_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let sk = BlsSecretKey::key_gen(&[9u8; 32]).unwrap();
        let jc = EntryCertificate::Jc(JoinCertificate {
            entries: (0..1400).map(|i| (i, 5)).collect(),
            aggregate_signature: sk.sign(b"x"),
        });
        let io = RecordingIo::new();
        assert!(ViewEntryWriter::new(&vote_log).write(&io, &jc).is_err());
        assert!(io.ops().is_empty());
        // The largest JC at 4,096 validators (1,366 entries) fits.
        let jc = EntryCertificate::Jc(JoinCertificate {
            entries: (0..1366).map(|i| (i, 5)).collect(),
            aggregate_signature: sk.sign(b"x"),
        });
        ViewEntryWriter::new(&vote_log).write(&io, &jc).unwrap();
        assert!(load_view_entry(&vote_log).best.is_some());
    }
}
