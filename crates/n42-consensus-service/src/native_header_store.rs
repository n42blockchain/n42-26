//! Durable store of Profile-1 native headers.
//!
//! A Profile-1 block hash is the keccak of its 24-element native header, and
//! reth's stored header does not re-encode to it. The process-wide registry in
//! `n42_consensus` keeps native headers in memory only (bounded, empty after a
//! restart), so without this store a restarted node cannot serve any block it
//! executed before the restart: by range, by hash or as headers only.
//!
//! The node appends the native header of every block reth makes canonical
//! (canonical-state notifications cover live commits, range catch-up and the
//! AM35 journal replay alike) and installs the store as the registry's
//! [`n42_consensus::NativeHeaderBackend`], so every lookup by hash falls back
//! to disk when the registry misses.
//!
//! File format (`native_headers.store` in the consensus data directory): a
//! sequence of frames
//!
//! ```text
//! magic "N42H" | version u8 | 3 reserved bytes | rlp length u32 LE
//!     | number u64 LE | hash 32 bytes | blake3(number | hash | rlp)[..8]
//!     | rlp
//! ```
//!
//! Appends are buffered per batch and never fsynced: a header missing after a
//! crash only means this node cannot serve that block. Opening the store scans
//! the frames and truncates the file at the first frame that is short,
//! oversized or fails its checksum (a torn tail). Every read re-checks that
//! the frame names the requested hash and that `keccak(rlp) == hash`, so a
//! damaged record is a miss, never a wrong header.
//!
//! Cost: about 1 KiB per block on disk (~11 MiB/day at 8 s blocks) and one
//! `B256 -> u64` index entry (~48 bytes) per block in memory.

use alloy_primitives::{B256, keccak256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

/// File name of the store inside the consensus data directory.
pub const NATIVE_HEADER_STORE_FILE: &str = "native_headers.store";

const FRAME_MAGIC: [u8; 4] = *b"N42H";
const FRAME_VERSION: u8 = 1;
const CHECKSUM_BYTES: usize = 8;
const FRAME_HEADER_BYTES: usize = 4 + 1 + 3 + 4 + 8 + 32 + CHECKSUM_BYTES;
/// Largest header accepted. A Profile-1 header is about 1 KiB.
const MAX_HEADER_BYTES: u32 = 1 << 20;

/// What [`NativeHeaderStore::open`] found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenReport {
    pub records: usize,
    pub max_number: Option<u64>,
    pub truncated_bytes: u64,
    pub truncation_reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Location {
    offset: u64,
    len: u32,
}

struct Writer {
    file: File,
    len: u64,
}

/// An append-only, hash-indexed file of native header encodings.
pub struct NativeHeaderStore {
    path: PathBuf,
    writer: Mutex<Writer>,
    reader: File,
    index: RwLock<Index>,
}

#[derive(Default)]
struct Index {
    by_hash: HashMap<B256, Location>,
    max_number: Option<u64>,
}

impl std::fmt::Debug for NativeHeaderStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeHeaderStore")
            .field("path", &self.path)
            .finish()
    }
}

fn checksum(number: u64, hash: &B256, rlp: &[u8]) -> [u8; CHECKSUM_BYTES] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&number.to_le_bytes());
    hasher.update(hash.as_slice());
    hasher.update(rlp);
    let mut out = [0u8; CHECKSUM_BYTES];
    out.copy_from_slice(&hasher.finalize().as_bytes()[..CHECKSUM_BYTES]);
    out
}

fn encode_frame(out: &mut Vec<u8>, number: u64, hash: &B256, rlp: &[u8]) {
    out.extend_from_slice(&FRAME_MAGIC);
    out.push(FRAME_VERSION);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&(rlp.len() as u32).to_le_bytes());
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(hash.as_slice());
    out.extend_from_slice(&checksum(number, hash, rlp));
    out.extend_from_slice(rlp);
}

struct FrameHeader {
    len: u32,
    number: u64,
    hash: B256,
    checksum: [u8; CHECKSUM_BYTES],
}

fn parse_frame_header(raw: &[u8; FRAME_HEADER_BYTES]) -> Result<FrameHeader, String> {
    if raw[..4] != FRAME_MAGIC {
        return Err("bad magic".into());
    }
    if raw[4] != FRAME_VERSION {
        return Err(format!("unknown version {}", raw[4]));
    }
    let len = u32::from_le_bytes(raw[8..12].try_into().expect("4 bytes"));
    if len == 0 || len > MAX_HEADER_BYTES {
        return Err(format!("bad header length {len}"));
    }
    let number = u64::from_le_bytes(raw[12..20].try_into().expect("8 bytes"));
    let hash = B256::from_slice(&raw[20..52]);
    let mut checksum = [0u8; CHECKSUM_BYTES];
    checksum.copy_from_slice(&raw[52..52 + CHECKSUM_BYTES]);
    Ok(FrameHeader {
        len,
        number,
        hash,
        checksum,
    })
}

impl NativeHeaderStore {
    /// Opens (or creates) the store at `path`, drops a torn tail and rebuilds
    /// the in-memory index.
    pub fn open(path: impl AsRef<Path>) -> io::Result<(Self, OpenReport)> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let file_len = file.metadata()?.len();
        let mut index = Index::default();
        let mut report = OpenReport::default();
        let mut offset = 0u64;
        {
            let mut reader = BufReader::with_capacity(1 << 20, file.try_clone()?);
            let mut header = [0u8; FRAME_HEADER_BYTES];
            let mut rlp = Vec::new();
            while offset < file_len {
                if file_len - offset < FRAME_HEADER_BYTES as u64 {
                    report.truncation_reason = Some("short frame header".into());
                    break;
                }
                reader.read_exact(&mut header)?;
                let frame = match parse_frame_header(&header) {
                    Ok(frame) => frame,
                    Err(reason) => {
                        report.truncation_reason = Some(reason);
                        break;
                    }
                };
                let frame_len = FRAME_HEADER_BYTES as u64 + u64::from(frame.len);
                if file_len - offset < frame_len {
                    report.truncation_reason = Some("short frame body".into());
                    break;
                }
                rlp.resize(frame.len as usize, 0);
                reader.read_exact(&mut rlp)?;
                if checksum(frame.number, &frame.hash, &rlp) != frame.checksum {
                    report.truncation_reason = Some("checksum mismatch".into());
                    break;
                }
                index.by_hash.insert(
                    frame.hash,
                    Location {
                        offset,
                        len: frame.len,
                    },
                );
                index.max_number = index.max_number.max(Some(frame.number));
                report.records += 1;
                offset += frame_len;
            }
        }
        if offset < file_len {
            report.truncated_bytes = file_len - offset;
            file.set_len(offset)?;
        }
        report.max_number = index.max_number;
        let reader = file.try_clone()?;
        Ok((
            Self {
                path,
                writer: Mutex::new(Writer { file, len: offset }),
                reader,
                index: RwLock::new(index),
            },
            report,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of stored headers.
    pub fn len(&self) -> usize {
        self.read_index().by_hash.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Highest block number stored.
    pub fn max_number(&self) -> Option<u64> {
        self.read_index().max_number
    }

    pub fn contains(&self, hash: &B256) -> bool {
        self.read_index().by_hash.contains_key(hash)
    }

    fn read_index(&self) -> std::sync::RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(|p| p.into_inner())
    }

    /// Appends the headers not yet stored with one write. Each entry is
    /// `(number, rlp)`; its hash is `keccak(rlp)`. Returns how many were
    /// written. On a write error the file is cut back so no partial frame
    /// stays in front of later appends.
    pub fn append_batch<'a>(
        &self,
        headers: impl IntoIterator<Item = (u64, &'a [u8])>,
    ) -> io::Result<usize> {
        let mut writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let mut buf = Vec::new();
        let mut pending: Vec<(B256, u64, Location)> = Vec::new();
        {
            let index = self.read_index();
            for (number, rlp) in headers {
                if rlp.is_empty() || rlp.len() > MAX_HEADER_BYTES as usize {
                    continue;
                }
                let hash = keccak256(rlp);
                if index.by_hash.contains_key(&hash)
                    || pending.iter().any(|(pending, _, _)| *pending == hash)
                {
                    continue;
                }
                let offset = writer.len + buf.len() as u64;
                encode_frame(&mut buf, number, &hash, rlp);
                pending.push((
                    hash,
                    number,
                    Location {
                        offset,
                        len: rlp.len() as u32,
                    },
                ));
            }
        }
        if pending.is_empty() {
            return Ok(0);
        }
        let start = writer.len;
        if let Err(error) = writer.file.write_all_at(&buf, start) {
            let _ = writer.file.set_len(start);
            return Err(error);
        }
        writer.len = start + buf.len() as u64;
        let mut index = self.index.write().unwrap_or_else(|p| p.into_inner());
        for (hash, number, location) in &pending {
            index.by_hash.insert(*hash, *location);
            index.max_number = index.max_number.max(Some(*number));
        }
        Ok(pending.len())
    }

    /// Appends one header; see [`Self::append_batch`].
    pub fn append(&self, number: u64, rlp: &[u8]) -> io::Result<bool> {
        Ok(self.append_batch([(number, rlp)])? == 1)
    }

    /// The stored headers of the top `heights` heights as `(number, rlp)`,
    /// siblings included, each checked as [`Self::get`] checks it. Reads every
    /// frame header of the file (the index holds no numbers): for a rare start
    /// check, not for serving. A damaged record in that range is an error.
    pub fn top_headers(&self, heights: u64) -> io::Result<Vec<(u64, Vec<u8>)>> {
        let end = self.writer.lock().unwrap_or_else(|p| p.into_inner()).len;
        let lowest = self
            .max_number()
            .map_or(0, |max| max.saturating_sub(heights.saturating_sub(1)));
        let damaged = |reason: String| io::Error::new(io::ErrorKind::InvalidData, reason);
        let mut top = Vec::new();
        let mut offset = 0u64;
        let mut raw = [0u8; FRAME_HEADER_BYTES];
        while offset < end {
            self.reader.read_exact_at(&mut raw, offset)?;
            let frame = parse_frame_header(&raw)
                .map_err(|reason| damaged(format!("native header store at {offset}: {reason}")))?;
            if frame.number >= lowest {
                let rlp = self.get(&frame.hash).ok_or_else(|| {
                    damaged(format!(
                        "stored native header {} {} is damaged",
                        frame.number, frame.hash
                    ))
                })?;
                top.push((frame.number, rlp));
            }
            offset += FRAME_HEADER_BYTES as u64 + u64::from(frame.len);
        }
        Ok(top)
    }

    /// The stored encoding of `hash`, verified: the frame must name `hash`,
    /// pass its checksum and its RLP must hash to `hash`.
    pub fn get(&self, hash: &B256) -> Option<Vec<u8>> {
        let location = *self.read_index().by_hash.get(hash)?;
        let mut frame = vec![0u8; FRAME_HEADER_BYTES + location.len as usize];
        self.reader.read_exact_at(&mut frame, location.offset).ok()?;
        let header: &[u8; FRAME_HEADER_BYTES] =
            frame[..FRAME_HEADER_BYTES].try_into().expect("header size");
        let parsed = parse_frame_header(header).ok()?;
        if parsed.hash != *hash || parsed.len != location.len {
            return None;
        }
        let rlp = frame.split_off(FRAME_HEADER_BYTES);
        if checksum(parsed.number, &parsed.hash, &rlp) != parsed.checksum
            || keccak256(&rlp) != *hash
        {
            return None;
        }
        Some(rlp)
    }
}

impl n42_consensus::NativeHeaderBackend for NativeHeaderStore {
    fn load(&self, hash: &B256) -> Option<Vec<u8>> {
        self.get(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn header(n: u64) -> Vec<u8> {
        // Any byte string works: the store keys it by its keccak.
        let mut raw = vec![0xf9, 0x02, 0x40];
        raw.extend_from_slice(&n.to_be_bytes());
        raw.extend(std::iter::repeat_n((n % 251) as u8, 600));
        raw
    }

    fn store_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(NATIVE_HEADER_STORE_FILE)
    }

    #[test]
    fn round_trip_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let (store, report) = NativeHeaderStore::open(store_path(&dir)).unwrap();
        assert_eq!(report, OpenReport::default());
        let headers: Vec<_> = (1..=5).map(header).collect();
        let written = store
            .append_batch(headers.iter().enumerate().map(|(i, h)| (i as u64 + 1, h.as_slice())))
            .unwrap();
        assert_eq!(written, 5);
        // Re-appending, also within one batch, writes nothing.
        assert_eq!(
            store
                .append_batch([(1, headers[0].as_slice()), (1, headers[0].as_slice())])
                .unwrap(),
            0
        );
        assert!(!store.append(2, &headers[1]).unwrap());
        for h in &headers {
            assert_eq!(store.get(&keccak256(h)).as_deref(), Some(h.as_slice()));
        }
        assert_eq!(store.get(&B256::repeat_byte(7)), None);
        assert_eq!(store.len(), 5);
        assert_eq!(store.max_number(), Some(5));
    }

    #[test]
    fn top_headers_include_siblings_and_refuse_a_damaged_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(&dir);
        let (store, _) = NativeHeaderStore::open(&path).unwrap();
        assert!(store.top_headers(2).unwrap().is_empty());
        for n in 1..=5 {
            store.append(n, &header(n)).unwrap();
        }
        // A sibling of block 4, stored last.
        store.append(4, &header(44)).unwrap();
        let expected = vec![(4, header(4)), (5, header(5)), (4, header(44))];
        assert_eq!(store.top_headers(2).unwrap(), expected);
        assert_eq!(store.top_headers(1024).unwrap().len(), 6);

        let frame = (FRAME_HEADER_BYTES + header(1).len()) as u64;
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[0x00], 3 * frame + FRAME_HEADER_BYTES as u64 + 10).unwrap();
        assert!(store.top_headers(2).is_err());
        assert_eq!(store.top_headers(1).unwrap(), [(5, header(5))]);
    }

    #[test]
    fn restart_reloads_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let headers: Vec<_> = (10..20).map(header).collect();
        {
            let (store, _) = NativeHeaderStore::open(store_path(&dir)).unwrap();
            for (i, h) in headers.iter().enumerate() {
                store.append(10 + i as u64, h).unwrap();
            }
        }
        let (store, report) = NativeHeaderStore::open(store_path(&dir)).unwrap();
        assert_eq!(report.records, 10);
        assert_eq!(report.max_number, Some(19));
        assert_eq!(report.truncated_bytes, 0);
        for h in &headers {
            assert_eq!(store.get(&keccak256(h)).as_deref(), Some(h.as_slice()));
        }
        // Appends continue after the reloaded records.
        let extra = header(20);
        assert!(store.append(20, &extra).unwrap());
        drop(store);
        let (store, report) = NativeHeaderStore::open(store_path(&dir)).unwrap();
        assert_eq!(report.records, 11);
        assert_eq!(store.get(&keccak256(&extra)), Some(extra));
    }

    #[test]
    fn torn_tail_is_truncated_and_appends_continue() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(&dir);
        let (a, b) = (header(1), header(2));
        let full_len = {
            let (store, _) = NativeHeaderStore::open(&path).unwrap();
            store.append(1, &a).unwrap();
            store.append(2, &b).unwrap();
            std::fs::metadata(&path).unwrap().len()
        };
        // Cut the last frame in the middle of its body.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(full_len - 100).unwrap();
        drop(file);
        let (store, report) = NativeHeaderStore::open(&path).unwrap();
        assert_eq!(report.records, 1);
        assert_eq!(report.truncation_reason.as_deref(), Some("short frame body"));
        assert!(report.truncated_bytes > 0);
        assert_eq!(store.get(&keccak256(&a)), Some(a.clone()));
        assert_eq!(store.get(&keccak256(&b)), None);
        assert!(store.append(2, &b).unwrap());
        drop(store);
        let (store, report) = NativeHeaderStore::open(&path).unwrap();
        assert_eq!(report.records, 2);
        assert_eq!(report.truncated_bytes, 0);
        assert_eq!(store.get(&keccak256(&b)), Some(b));

        // Garbage (a zero-filled tail after a crash) is dropped as well.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0u8; 300]).unwrap();
        drop(file);
        let (_, report) = NativeHeaderStore::open(&path).unwrap();
        assert_eq!(report.records, 2);
        assert_eq!(report.truncated_bytes, 300);
        assert_eq!(report.truncation_reason.as_deref(), Some("bad magic"));
    }

    #[test]
    fn corrupted_record_is_never_served() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(&dir);
        let a = header(1);
        let hash = keccak256(&a);
        let (store, _) = NativeHeaderStore::open(&path).unwrap();
        store.append(1, &a).unwrap();
        // Flip one RLP byte behind the store's back: the indexed frame no
        // longer hashes to its key, so the read is a miss.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[0x00], (FRAME_HEADER_BYTES + 10) as u64).unwrap();
        drop(file);
        assert_eq!(store.get(&hash), None);
        // A frame whose rlp and checksum were rewritten consistently but
        // whose rlp does not hash to the frame's hash is also refused.
        let forged = header(9);
        let mut frame = Vec::new();
        encode_frame(&mut frame, 1, &hash, &forged);
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(0).unwrap();
        file.write_all_at(&frame, 0).unwrap();
        drop(file);
        drop(store);
        let (store, report) = NativeHeaderStore::open(&path).unwrap();
        assert_eq!(report.records, 1, "the frame itself is well formed");
        assert_eq!(store.get(&hash), None, "keccak(rlp) != hash must be refused");
    }

    #[test]
    fn backend_lookup_checks_the_hash() {
        use n42_consensus::NativeHeaderBackend;
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = NativeHeaderStore::open(store_path(&dir)).unwrap();
        let a = header(3);
        store.append(3, &a).unwrap();
        assert_eq!(store.load(&keccak256(&a)), Some(a));
        assert_eq!(store.load(&B256::ZERO), None);
    }
}
