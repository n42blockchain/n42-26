//! Durable signed-height record (Light client proof v1, §5 rule 3 "No equivocation").
//!
//! The phone keeps, per `(device key, chain_id, genesis G)`, the block hash and
//! the digest of the full signed message it released at each height above
//! `signed_floor`. Before a receipt signature is released the record is written
//! durably (temp file, `fsync`, rename, `fsync` of the directory). The policy is:
//!
//! - a height `<= signed_floor` is refused;
//! - a height that is already recorded is re-signed only for the identical
//!   message (same block hash and same message digest: an idempotent re-send);
//!   anything else there is refused;
//! - otherwise the height must be above the highest recorded height (the
//!   record is monotonic: an unsigned gap below the top is refused, never
//!   filled).
//!
//! A persistent record that is missing while the key is present is the
//! "restored key" case ([`Floor::Pending`]): the record never starts empty.
//! The floor is set once, either explicitly
//! ([`SignedHeightRecord::set_restore_floor`]) or, failing that, to the height
//! of the first verified block offered for signing (that block is refused, and
//! only later heights are signed).
//!
//! A record that is present but corrupt (bad checksum, wrong length, wrong
//! key) is moved aside as `*.corrupt-<unix_ms>` and means the key certainly
//! signed before ([`Floor::Required`]): the first verified block does NOT
//! set the floor. Nothing is signed until the floor is set explicitly, and
//! it is then never below the highest height salvaged from the damaged file.
//! The same holds on a later open while a `*.corrupt-*` copy exists and no
//! record does.
//!
//! A record file that is present but cannot be read (any read error other than
//! "not found": a locked device, `EACCES`, `EIO`) is NOT the restored-key case.
//! The open fails and the file is left untouched, so a record that is intact
//! but temporarily out of reach is never replaced.
//!
//! One context per record: the open is refused while the same record id is
//! open in this process (whatever directory it was opened through), and an
//! exclusive lock on `<record>.lock` is held for the life of the record, so a
//! second process on the same directory is refused too. Two processes using
//! two different directories for one key cannot be detected here; the app must
//! use one record directory per key.
//!
//! An ephemeral record (the legacy `n42_verifier_init`, which generates a new
//! random key on every start) lives only in memory: that key has never signed
//! anything before, so starting it empty is correct, and it cannot outlive the
//! process.

use crate::file_lock;
use alloy_primitives::B256;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tracing::{info, warn};

/// Record format version. Version 2 added the signed-message digest to each
/// entry. Version 1 (entries of `height ‖ block_hash` only) was never released;
/// a file with that version fails the magic check and is handled as corrupt.
pub(crate) const RECORD_FORMAT_VERSION: u16 = 2;

/// File magic: "N42SHR" + format version (2 bytes, big-endian).
pub(crate) const RECORD_MAGIC: [u8; 8] = *b"N42SHR\x00\x02";

/// Domain separator for the record id.
pub(crate) const RECORD_ID_DOMAIN: &[u8] = b"N42/phone-signed-height-record/v1";

/// Maximum heights kept. Beyond this the oldest entry is pruned by raising
/// `signed_floor` to its height, which only ever refuses more.
pub(crate) const MAX_ENTRIES: usize = 1024;

const HEADER_LEN: usize = 8 + 48 + 8 + 32 + 8 + 4;
const ENTRY_LEN: usize = 8 + 32 + 32;
const CHECKSUM_LEN: usize = 32;

/// Record ids currently open in this process. Keyed by record id, not by
/// path: a second context for the same `(key, chain, genesis)` is refused even
/// when it names another directory, where it would start a second record.
static OPEN_RECORDS: LazyLock<Mutex<HashSet<B256>>> = LazyLock::new(Default::default);

/// What a record is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordKey {
    pub pubkey: [u8; 48],
    pub chain_id: u64,
    pub genesis: B256,
}

impl RecordKey {
    /// `sha256(domain ‖ pubkey 48 ‖ chain_id u64 BE ‖ genesis 32)`.
    pub(crate) fn record_id(&self) -> B256 {
        let mut h = Sha256::new();
        h.update(RECORD_ID_DOMAIN);
        h.update(self.pubkey);
        h.update(self.chain_id.to_be_bytes());
        h.update(self.genesis.as_slice());
        B256::from_slice(&h.finalize())
    }

    /// File name of the record in its directory.
    pub(crate) fn file_name(&self) -> String {
        format!("signed-height-{}.rec", hex::encode(self.record_id()))
    }
}

/// What was signed at one height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SignedEntry {
    pub block_hash: B256,
    /// `sha256` of the exact message the signature covers.
    pub message_digest: B256,
}

/// The lower bound below which nothing is signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Floor {
    /// Ephemeral fresh key only: no floor.
    Unbounded,
    /// Restored key (no record at all) whose floor is not set yet: nothing is
    /// signed. The floor is set explicitly or by the first verified block.
    Pending,
    /// The record was found corrupt, so the key certainly signed before:
    /// nothing is signed until the floor is set explicitly. `min` is the
    /// highest height salvaged from the damaged file (0 if none); the floor
    /// is never set below it.
    Required { min: u64 },
    /// Every height `<= floor` is refused.
    At(u64),
}

/// How a persistent record was found on open.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LoadOutcome {
    Ephemeral,
    Loaded,
    Missing,
    Corrupt,
}

/// A granted signing authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authorization {
    /// New height recorded durably.
    Recorded,
    /// The identical message was recorded before: idempotent re-send.
    AlreadyRecorded,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RecordError {
    #[error("height {height} is at or below signed_floor {floor}")]
    BelowFloor { height: u64, floor: u64 },
    #[error("height {height} already signed for {signed}, refusing {offered}")]
    Equivocation {
        height: u64,
        signed: B256,
        offered: B256,
    },
    #[error(
        "height {height} already signed for {block_hash} with another message, refusing a second one"
    )]
    MessageMismatch { height: u64, block_hash: B256 },
    #[error("height {height} is below the last signed height {last} and was not signed")]
    NotMonotonic { height: u64, last: u64 },
    #[error("restored key: signed_floor set to {floor}; signing only above it")]
    FloorSetOnRestore { floor: u64 },
    #[error(
        "corrupt record: signed_floor must be set explicitly before anything is signed (salvaged minimum {min})"
    )]
    FloorRequired { min: u64 },
    #[error("signed_floor can only be set once, for a restored key")]
    FloorAlreadySet,
    #[error(
        "record {path} has format version {found}, this library reads version {RECORD_FORMAT_VERSION}; left untouched"
    )]
    UnsupportedVersion { path: String, found: u16 },
    #[error("record {0} is already open (in this process or another one)")]
    InUse(String),
    #[error("record {path} is present but cannot be read; left untouched: {source}")]
    Unreadable { path: String, source: io::Error },
    #[error("record write failed: {0}")]
    Io(#[from] io::Error),
}

impl RecordError {
    /// Whether this is a policy refusal (as opposed to an I/O failure).
    pub(crate) fn is_refusal(&self) -> bool {
        !matches!(
            self,
            Self::Io(_)
                | Self::InUse(_)
                | Self::Unreadable { .. }
                | Self::UnsupportedVersion { .. }
                | Self::FloorRequired { .. }
                | Self::FloorAlreadySet
        )
    }
}

/// Removes the record id from [`OPEN_RECORDS`] on drop.
#[derive(Debug)]
struct OpenGuard(B256);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let mut open = OPEN_RECORDS.lock().unwrap_or_else(|p| p.into_inner());
        open.remove(&self.0);
    }
}

/// The exclusive lock on `<record>.lock`, released on drop.
///
/// The lock is released explicitly instead of by closing the file: a child
/// process forked at that moment holds a copy of the descriptor until its
/// `exec`, and the lock would stay held through that copy, refusing an
/// immediate reopen.
#[derive(Debug)]
struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        if let Err(e) = file_lock::unlock(&self.0) {
            warn!(error = %e, "could not release the signed-height record lock");
        }
    }
}

#[derive(Debug)]
enum Backing {
    Memory,
    File {
        dir: PathBuf,
        path: PathBuf,
        tmp: PathBuf,
        /// Holds the exclusive lock on `<record>.lock` until the record is dropped.
        _lock: LockFile,
        _guard: OpenGuard,
    },
}

/// The signed-height record of one `(device key, chain_id, G)`.
#[derive(Debug)]
pub(crate) struct SignedHeightRecord {
    key: RecordKey,
    record_id: B256,
    floor: Floor,
    entries: BTreeMap<u64, SignedEntry>,
    backing: Backing,
    load: LoadOutcome,
    /// Test-only fault: fail after the temp file is synced, before the rename.
    #[cfg(test)]
    pub(crate) fail_before_rename: bool,
}

impl SignedHeightRecord {
    /// An in-memory record for a key generated in this process.
    pub(crate) fn ephemeral(key: RecordKey) -> Self {
        Self {
            record_id: key.record_id(),
            key,
            floor: Floor::Unbounded,
            entries: BTreeMap::new(),
            backing: Backing::Memory,
            load: LoadOutcome::Ephemeral,
            #[cfg(test)]
            fail_before_rename: false,
        }
    }

    /// Opens (or prepares) the persistent record of `key` under `dir`.
    ///
    /// A missing record yields [`Floor::Pending`] (the first verified block
    /// may set the floor). A corrupt record yields [`Floor::Required`] (only
    /// an explicit floor, at least the salvaged height) and is moved aside
    /// (`*.corrupt-<unix_ms>`); so does a missing record next to such a
    /// copy. A record that is
    /// present but cannot be read fails the open with
    /// [`RecordError::Unreadable`] and is left untouched. A record that is
    /// already open, in this process (by record id) or in another one (lock
    /// file), fails with [`RecordError::InUse`].
    pub(crate) fn open(dir: &Path, key: RecordKey) -> Result<Self, RecordError> {
        let record_id = key.record_id();
        fs::create_dir_all(dir)?;
        // Canonicalize once: every path below is derived from this, so a
        // relative `dir` keeps working after a later change of directory.
        let dir = dir.canonicalize()?;
        let name = key.file_name();
        let path = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        {
            let mut open = OPEN_RECORDS.lock().unwrap_or_else(|p| p.into_inner());
            if !open.insert(record_id) {
                return Err(RecordError::InUse(path.display().to_string()));
            }
        }
        let guard = OpenGuard(record_id);

        // Exclusive advisory lock against a second process on this directory.
        // A filesystem without lock support fails the open (fail closed).
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{name}.lock")))?;
        match file_lock::try_lock_exclusive(&lock) {
            Ok(true) => {}
            Ok(false) => return Err(RecordError::InUse(path.display().to_string())),
            Err(e) => return Err(RecordError::Io(e)),
        }
        let lock = LockFile(lock);

        let unreadable = |source: io::Error| {
            // Present but out of reach (locked device, EACCES, EIO), or not a
            // regular file: the record may be intact. Never treat it as lost;
            // never write over it. The caller retries the open later.
            warn!(%record_id, error = %source, "signed-height record unreadable; open refused");
            RecordError::Unreadable {
                path: path.display().to_string(),
                source,
            }
        };
        // Look at the path itself first, without following a link: a dangling
        // symlink reads as "not found" although a record was put there.
        let present = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => true,
            Ok(_) => return Err(unreadable(io::Error::other("not a regular file"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(unreadable(e)),
        };
        // Corrupt copies moved aside by an earlier open whose floor was never
        // set: the explicit-floor requirement survives a restart.
        let aside_min = salvage_from_aside(&dir, &name, &key);

        let (floor, entries, load) = if present {
            // `NotFound` here means the file vanished after the check above;
            // that is refused as well.
            let bytes = fs::read(&path).map_err(unreadable)?;
            match decode(&bytes, &key) {
                Ok((floor, entries)) => (Floor::At(floor), entries, LoadOutcome::Loaded),
                Err(reason) => {
                    if let Some(found) = foreign_version(&bytes) {
                        // An intact record written by another (newer) library
                        // version: not ours to discard.
                        warn!(%record_id, found, "signed-height record has an unknown format version; open refused");
                        return Err(RecordError::UnsupportedVersion {
                            path: path.display().to_string(),
                            found,
                        });
                    }
                    let min = salvage_min_floor(&bytes, &key).max(aside_min).unwrap_or(0);
                    warn!(%record_id, reason, min, "signed-height record corrupt; explicit floor required");
                    let ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    let aside = dir.join(format!("{name}.corrupt-{ms}"));
                    if let Err(e) = fs::rename(&path, &aside) {
                        warn!(%record_id, error = %e, "could not move corrupt record aside");
                    }
                    (
                        Floor::Required { min },
                        BTreeMap::new(),
                        LoadOutcome::Corrupt,
                    )
                }
            }
        } else if let Some(min) = aside_min {
            info!(%record_id, min, "no signed-height record, but a corrupt copy was set aside; explicit floor required");
            (
                Floor::Required { min },
                BTreeMap::new(),
                LoadOutcome::Corrupt,
            )
        } else {
            info!(%record_id, "no signed-height record; restored-key case");
            (Floor::Pending, BTreeMap::new(), LoadOutcome::Missing)
        };
        // A stale temp file is a write that never got renamed: never signed.
        let _ = fs::remove_file(&tmp);

        Ok(Self {
            key,
            record_id,
            floor,
            entries,
            backing: Backing::File {
                dir,
                path,
                tmp,
                _lock: lock,
                _guard: guard,
            },
            load,
            #[cfg(test)]
            fail_before_rename: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn floor(&self) -> Floor {
        self.floor
    }

    pub(crate) fn last_signed(&self) -> Option<(u64, B256)> {
        self.entries
            .last_key_value()
            .map(|(h, e)| (*h, e.block_hash))
    }

    /// Sets `signed_floor` of a restored key, once, durably. After a corrupt
    /// record the floor is raised to the height salvaged from it if `floor`
    /// is lower (a higher floor only ever refuses more).
    pub(crate) fn set_restore_floor(&mut self, floor: u64) -> Result<(), RecordError> {
        let prev = self.floor;
        let floor = match prev {
            Floor::Pending => floor,
            Floor::Required { min } => floor.max(min),
            Floor::Unbounded | Floor::At(_) => return Err(RecordError::FloorAlreadySet),
        };
        self.floor = Floor::At(floor);
        if let Err(e) = self.persist() {
            self.floor = prev;
            return Err(e.into());
        }
        info!(record_id = %self.record_id, floor, "signed_floor set for restored key");
        Ok(())
    }

    /// Decides whether the message with digest `message_digest`, for block
    /// `hash` at `height`, may be signed and, if the height is new, records it
    /// durably before returning. The caller signs only on `Ok`, and only the
    /// message whose digest it passed.
    pub(crate) fn authorize(
        &mut self,
        height: u64,
        hash: B256,
        message_digest: B256,
    ) -> Result<Authorization, RecordError> {
        match self.floor {
            Floor::Pending => {
                // Restored key without an explicit floor: the first verified
                // block is the highest height known; it becomes the floor.
                self.set_restore_floor(height)?;
                return Err(RecordError::FloorSetOnRestore { floor: height });
            }
            Floor::Required { min } => {
                // A corrupt record: the key signed before, at heights this
                // library can no longer see. The height of a packet (which the
                // hub chooses) must not become the floor.
                return Err(RecordError::FloorRequired { min });
            }
            Floor::At(floor) if height <= floor => {
                return Err(RecordError::BelowFloor { height, floor });
            }
            _ => {}
        }
        if let Some(signed) = self.entries.get(&height) {
            return if signed.block_hash != hash {
                Err(RecordError::Equivocation {
                    height,
                    signed: signed.block_hash,
                    offered: hash,
                })
            } else if signed.message_digest != message_digest {
                // Same block hash, but another message (for example another
                // receipts root): a second signature at this height.
                Err(RecordError::MessageMismatch {
                    height,
                    block_hash: hash,
                })
            } else {
                Ok(Authorization::AlreadyRecorded)
            };
        }
        if let Some((last, _)) = self.last_signed()
            && height < last
        {
            return Err(RecordError::NotMonotonic { height, last });
        }

        let prev_floor = self.floor;
        self.entries.insert(
            height,
            SignedEntry {
                block_hash: hash,
                message_digest,
            },
        );
        let mut pruned = Vec::new();
        while self.entries.len() > MAX_ENTRIES {
            if let Some((h, b)) = self.entries.pop_first() {
                self.floor = Floor::At(h);
                pruned.push((h, b));
            }
        }
        if let Err(e) = self.persist() {
            self.entries.remove(&height);
            self.entries.extend(pruned);
            self.floor = prev_floor;
            return Err(e.into());
        }
        Ok(Authorization::Recorded)
    }

    /// JSON summary for the SDK.
    pub(crate) fn info_json(&self) -> serde_json::Value {
        let (floor, pending, required, min) = match self.floor {
            Floor::Unbounded => (None, false, false, None),
            Floor::Pending => (None, true, false, None),
            Floor::Required { min } => (None, true, true, Some(min)),
            Floor::At(f) => (Some(f), false, false, None),
        };
        serde_json::json!({
            "record_id": format!("{:#x}", self.record_id),
            "persistent": matches!(self.backing, Backing::File { .. }),
            "format_version": RECORD_FORMAT_VERSION,
            "load": self.load,
            "chain_id": self.key.chain_id,
            "genesis": format!("{:#x}", self.key.genesis),
            "signed_floor": floor,
            "floor_pending": pending,
            "floor_required": required,
            "salvaged_min_floor": min,
            "last_signed_height": self.last_signed().map(|(h, _)| h),
            "entries": self.entries.len(),
        })
    }

    fn persist(&self) -> io::Result<()> {
        let Backing::File { dir, path, tmp, .. } = &self.backing else {
            return Ok(());
        };
        let Floor::At(floor) = self.floor else {
            // Only a set floor is ever written.
            return Err(io::Error::other(
                "refusing to write a record without a floor",
            ));
        };
        let bytes = encode(&self.key, floor, &self.entries);
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        #[cfg(test)]
        if self.fail_before_rename {
            return Err(io::Error::other("injected fault before rename"));
        }
        fs::rename(tmp, path)?;
        sync_dir(dir)
    }
}

/// Makes the rename durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let res = File::open(dir).and_then(|d| d.sync_all());
        // Apple's directory fsync may be unsupported; the file itself was
        // flushed with F_FULLFSYNC (std's sync_all) and APFS renames are atomic.
        #[cfg(target_vendor = "apple")]
        if let Err(e) = res {
            warn!(error = %e, "directory fsync failed; continuing on Apple platform");
            return Ok(());
        }
        res
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, File::open);
        Ok(())
    }
}

/// Serializes a record.
///
/// ```text
/// magic 8 ("N42SHR" ‖ version u16 BE = 2) ‖ pubkey 48 ‖ chain_id u64 LE ‖ genesis 32
/// ‖ signed_floor u64 LE ‖ count u32 LE
/// ‖ count × (height u64 LE ‖ block_hash 32 ‖ message_digest 32),
///   heights strictly ascending, all > signed_floor
/// ‖ sha256(all preceding bytes) 32
/// ```
///
/// `message_digest` is `sha256` of the exact bytes the receipt signature covers.
pub(crate) fn encode(key: &RecordKey, floor: u64, entries: &BTreeMap<u64, SignedEntry>) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + entries.len() * ENTRY_LEN + CHECKSUM_LEN);
    out.extend_from_slice(&RECORD_MAGIC);
    out.extend_from_slice(&key.pubkey);
    out.extend_from_slice(&key.chain_id.to_le_bytes());
    out.extend_from_slice(key.genesis.as_slice());
    out.extend_from_slice(&floor.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (h, e) in entries {
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(e.block_hash.as_slice());
        out.extend_from_slice(e.message_digest.as_slice());
    }
    let sum = Sha256::digest(&out);
    out.extend_from_slice(&sum);
    out
}

/// The format version of a record that is intact (magic prefix and checksum
/// are right) but written in a version this library does not read. Version 1
/// was never released and is not reported here: it is handled as corrupt.
fn foreign_version(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 8 + CHECKSUM_LEN || bytes[..6] != RECORD_MAGIC[..6] {
        return None;
    }
    let found = u16::from_be_bytes([bytes[6], bytes[7]]);
    if found == RECORD_FORMAT_VERSION || found == 1 {
        return None;
    }
    let (body, sum) = bytes.split_at(bytes.len() - CHECKSUM_LEN);
    (Sha256::digest(body).as_slice() == sum).then_some(found)
}

/// The highest height that can still be read from a damaged record of `key`:
/// its floor and the heights of its leading well-formed entries. `None` when
/// the header does not parse or belongs to another key, chain or genesis.
///
/// The checksum did not hold, so this is a lower bound for the new floor, not
/// a trusted value: a damaged height can only raise the floor.
fn salvage_min_floor(bytes: &[u8], key: &RecordKey) -> Option<u64> {
    if bytes.len() < HEADER_LEN
        || bytes[..8] != RECORD_MAGIC
        || bytes[8..56] != key.pubkey
        || bytes[56..64] != key.chain_id.to_le_bytes()
        || bytes[64..96] != key.genesis[..]
    {
        return None;
    }
    let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().expect("8 bytes"));
    let mut best = u64_at(96);
    let count = u32::from_le_bytes(bytes[104..108].try_into().expect("4 bytes")) as usize;
    for i in 0..count.min(MAX_ENTRIES) {
        let o = HEADER_LEN + i * ENTRY_LEN;
        if o + ENTRY_LEN > bytes.len() {
            break;
        }
        let h = u64_at(o);
        if h <= best {
            break;
        }
        best = h;
    }
    Some(best)
}

/// Salvages from every `<name>.corrupt-*` file in `dir`. `Some` when at least
/// one such file exists (with 0 when nothing could be read from them).
fn salvage_from_aside(dir: &Path, name: &str, key: &RecordKey) -> Option<u64> {
    let prefix = format!("{name}.corrupt-");
    let mut found = None;
    for entry in fs::read_dir(dir).ok()?.filter_map(|e| e.ok()) {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let min = fs::read(entry.path())
            .ok()
            .and_then(|bytes| salvage_min_floor(&bytes, key))
            .unwrap_or(0);
        found = Some(found.map_or(min, |f: u64| f.max(min)));
    }
    found
}

/// Parses and validates a record against `key`.
pub(crate) fn decode(
    bytes: &[u8],
    key: &RecordKey,
) -> Result<(u64, BTreeMap<u64, SignedEntry>), &'static str> {
    if bytes.len() < HEADER_LEN + CHECKSUM_LEN {
        return Err("short record");
    }
    let (body, sum) = bytes.split_at(bytes.len() - CHECKSUM_LEN);
    if Sha256::digest(body).as_slice() != sum {
        return Err("checksum mismatch");
    }
    let u64_at = |o: usize| u64::from_le_bytes(body[o..o + 8].try_into().expect("8 bytes"));
    if body[..8] != RECORD_MAGIC {
        return Err("bad magic or version");
    }
    if body[8..56] != key.pubkey {
        return Err("pubkey mismatch");
    }
    if u64_at(56) != key.chain_id {
        return Err("chain_id mismatch");
    }
    if body[64..96] != key.genesis[..] {
        return Err("genesis mismatch");
    }
    let floor = u64_at(96);
    let count = u32::from_le_bytes(body[104..108].try_into().expect("4 bytes")) as usize;
    if count > MAX_ENTRIES {
        return Err("too many entries");
    }
    if body.len() != HEADER_LEN + count * ENTRY_LEN {
        return Err("length mismatch");
    }
    let mut entries = BTreeMap::new();
    let mut prev = floor;
    for i in 0..count {
        let o = HEADER_LEN + i * ENTRY_LEN;
        let h = u64_at(o);
        if h <= prev {
            return Err("heights not ascending above floor");
        }
        prev = h;
        entries.insert(
            h,
            SignedEntry {
                block_hash: B256::from_slice(&body[o + 8..o + 40]),
                message_digest: B256::from_slice(&body[o + 40..o + ENTRY_LEN]),
            },
        );
    }
    Ok((floor, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8, chain_id: u64, genesis: u8) -> RecordKey {
        RecordKey {
            pubkey: [seed; 48],
            chain_id,
            genesis: B256::repeat_byte(genesis),
        }
    }

    fn h(b: u8) -> B256 {
        B256::repeat_byte(b)
    }

    impl SignedHeightRecord {
        /// `authorize` with a message digest derived from the hash, for tests
        /// that only vary the block hash.
        fn auth(&mut self, height: u64, hash: B256) -> Result<Authorization, RecordError> {
            self.authorize(height, hash, hash)
        }
    }

    fn entry(b: u8) -> SignedEntry {
        SignedEntry {
            block_hash: h(b),
            message_digest: h(b),
        }
    }

    /// Opens a record and sets its floor (the normal state after first use).
    fn open_with_floor(dir: &Path, k: RecordKey, floor: u64) -> SignedHeightRecord {
        let mut r = SignedHeightRecord::open(dir, k).unwrap();
        r.set_restore_floor(floor).unwrap();
        r
    }

    #[test]
    fn signs_only_above_last_and_resigns_same_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = open_with_floor(dir.path(), key(1, 7, 9), 10);
        assert!(matches!(
            r.auth(10, h(1)),
            Err(RecordError::BelowFloor { .. })
        ));
        assert_eq!(r.auth(11, h(1)).unwrap(), Authorization::Recorded);
        assert_eq!(r.auth(13, h(3)).unwrap(), Authorization::Recorded);
        assert_eq!(r.auth(11, h(1)).unwrap(), Authorization::AlreadyRecorded);
        assert!(matches!(
            r.auth(13, h(4)),
            Err(RecordError::Equivocation { .. })
        ));
        // Unsigned gap below the top is refused (monotonic).
        assert!(matches!(
            r.auth(12, h(2)),
            Err(RecordError::NotMonotonic { .. })
        ));
        assert_eq!(r.auth(14, h(4)).unwrap(), Authorization::Recorded);
    }

    #[test]
    fn record_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(21, 7, 9);
        {
            let mut r = open_with_floor(dir.path(), k, 0);
            r.auth(5, h(5)).unwrap();
        }
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.floor(), Floor::At(0));
        assert_eq!(r.last_signed(), Some((5, h(5))));
        assert!(r.auth(5, h(6)).is_err());
        assert!(r.auth(4, h(4)).is_err());
    }

    /// Child half of the crash test: record, then die before any send.
    fn crash_child(dir: &Path) -> ! {
        let mut r = open_with_floor(dir, key(22, 7, 9), 100);
        assert_eq!(r.auth(101, h(0xaa)).unwrap(), Authorization::Recorded);
        // The signature would be built and sent here; the process dies first.
        std::process::abort();
    }

    #[test]
    fn crash_between_record_write_and_send() {
        const ENV: &str = "N42_SHR_CRASH_CHILD_DIR";
        if let Ok(dir) = std::env::var(ENV) {
            crash_child(Path::new(&dir));
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "signed_record::tests::crash_between_record_write_and_send",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(ENV, dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "child must die by abort");

        let mut r = SignedHeightRecord::open(dir.path(), key(22, 7, 9)).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.last_signed(), Some((101, h(0xaa))));
        // Idempotent re-send of the same (height, hash).
        assert_eq!(
            r.auth(101, h(0xaa)).unwrap(),
            Authorization::AlreadyRecorded
        );
        // A different hash at that height is refused.
        assert!(matches!(
            r.auth(101, h(0xbb)),
            Err(RecordError::Equivocation { .. })
        ));
        assert_eq!(r.auth(102, h(0xbb)).unwrap(), Authorization::Recorded);
    }

    #[test]
    fn second_key_and_second_chain_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let a = key(23, 7, 9);
        let b_key = key(24, 7, 9);
        let b_chain = key(23, 8, 9);
        let b_genesis = key(23, 7, 10);
        let ids: HashSet<_> = [a, b_key, b_chain, b_genesis]
            .iter()
            .map(RecordKey::record_id)
            .collect();
        assert_eq!(ids.len(), 4);

        let mut ra = open_with_floor(dir.path(), a, 0);
        ra.auth(50, h(1)).unwrap();
        for other in [b_key, b_chain, b_genesis] {
            // The other record starts in the restored-key state: it neither
            // shares nor resets record a.
            let mut ro = SignedHeightRecord::open(dir.path(), other).unwrap();
            assert_eq!(ro.load, LoadOutcome::Missing);
            assert_eq!(ro.floor(), Floor::Pending);
            ro.set_restore_floor(0).unwrap();
            assert_eq!(ro.auth(50, h(2)).unwrap(), Authorization::Recorded);
            ro.auth(60, h(2)).unwrap();
        }
        drop(ra);
        let mut ra = SignedHeightRecord::open(dir.path(), a).unwrap();
        assert_eq!(ra.last_signed(), Some((50, h(1))));
        assert!(ra.auth(50, h(2)).is_err());
        // A record file copied under another key's name is rejected as corrupt.
        drop(ra);
        fs::copy(
            dir.path().join(a.file_name()),
            dir.path().join(b_key.file_name()),
        )
        .unwrap();
        let rb = SignedHeightRecord::open(dir.path(), b_key).unwrap();
        assert_eq!(rb.load, LoadOutcome::Corrupt);
        assert_eq!(rb.floor(), Floor::Required { min: 0 });
    }

    #[test]
    fn same_record_cannot_be_opened_twice() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(3, 7, 9);
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert!(matches!(
            SignedHeightRecord::open(dir.path(), k),
            Err(RecordError::InUse(_))
        ));
        drop(r);
        SignedHeightRecord::open(dir.path(), k).unwrap();
    }

    #[test]
    fn restored_key_sets_floor_once_from_first_block() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(4, 7, 9);
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.floor(), Floor::Pending);
        // Nothing is written while the floor is pending.
        assert!(!dir.path().join(k.file_name()).exists());
        assert!(matches!(
            r.auth(200, h(1)),
            Err(RecordError::FloorSetOnRestore { floor: 200 })
        ));
        assert_eq!(r.floor(), Floor::At(200));
        assert!(r.auth(200, h(1)).is_err());
        assert!(r.auth(150, h(1)).is_err());
        assert!(matches!(
            r.set_restore_floor(10),
            Err(RecordError::FloorAlreadySet)
        ));
        assert_eq!(r.auth(201, h(1)).unwrap(), Authorization::Recorded);
        drop(r);
        // The floor is durable: reopening is not a restore again.
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.floor(), Floor::At(200));
    }

    #[test]
    fn restored_key_explicit_floor() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(5, 7, 9);
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        r.set_restore_floor(300).unwrap();
        assert!(r.auth(300, h(1)).is_err());
        assert_eq!(r.auth(301, h(1)).unwrap(), Authorization::Recorded);
    }

    /// A corrupt record means the key signed before: the first packet must
    /// not choose the floor (N2). An explicit floor is required, it is never
    /// below what the damaged file still shows, and this survives a restart.
    #[test]
    fn corrupt_record_requires_an_explicit_floor() {
        type Damage = fn(&mut Vec<u8>);
        // (name, damage, height salvaged from the damaged file)
        let cases: [(&str, Damage, u64); 5] = [
            ("bit flip in the binding", |b| b[60] ^= 1, 0),
            (
                "bit flip in an entry hash",
                |b| b[HEADER_LEN + 20] ^= 1,
                410,
            ),
            ("truncated", |b| b.truncate(b.len() - 1), 410),
            ("empty", |b| b.clear(), 0),
            ("garbage", |b| *b = vec![0xff; 300], 0),
        ];
        for (name, damage, salvaged) in cases {
            let dir = tempfile::tempdir().unwrap();
            let k = key(6, 7, 9);
            {
                let mut r = open_with_floor(dir.path(), k, 0);
                for i in 400..=410 {
                    r.auth(i, h(1)).unwrap();
                }
            }
            let path = dir.path().join(k.file_name());
            let mut bytes = fs::read(&path).unwrap();
            damage(&mut bytes);
            fs::write(&path, &bytes).unwrap();

            let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
            assert_eq!(r.load, LoadOutcome::Corrupt, "{name}");
            assert_eq!(r.floor(), Floor::Required { min: salvaged }, "{name}");
            // Moved aside, never silently reused or overwritten in place.
            assert!(!path.exists(), "{name}");
            let aside = fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
            assert!(aside, "{name}");
            // The review's probe: the first packet neither sets the floor nor
            // opens the way for a second hash at a signed height.
            for height in [400, 405, 500] {
                assert!(
                    matches!(
                        r.auth(height, h(2)),
                        Err(RecordError::FloorRequired { min }) if min == salvaged
                    ),
                    "{name}"
                );
            }
            assert_eq!(r.floor(), Floor::Required { min: salvaged }, "{name}");
            assert!(!path.exists(), "{name}: nothing written while required");
            drop(r);

            // A restart finds no record, only the copy set aside: still required.
            let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
            assert_eq!(r.load, LoadOutcome::Corrupt, "{name}");
            assert_eq!(r.floor(), Floor::Required { min: salvaged }, "{name}");
            assert!(r.auth(500, h(2)).is_err(), "{name}");

            // An explicit floor below the salvaged height is raised to it.
            r.set_restore_floor(100).unwrap();
            let floor = salvaged.max(100);
            assert_eq!(r.floor(), Floor::At(floor), "{name}");
            assert!(
                matches!(r.auth(floor, h(2)), Err(RecordError::BelowFloor { .. })),
                "{name}"
            );
            assert_eq!(r.auth(floor + 1, h(2)).unwrap(), Authorization::Recorded);
            assert!(matches!(
                r.set_restore_floor(1000),
                Err(RecordError::FloorAlreadySet)
            ));
            drop(r);
            let r = SignedHeightRecord::open(dir.path(), k).unwrap();
            assert_eq!(r.load, LoadOutcome::Loaded, "{name}");
            assert_eq!(r.floor(), Floor::At(floor), "{name}");
        }
    }

    #[test]
    fn salvage_reads_floor_and_leading_entries_only() {
        let k = key(18, 7, 9);
        let mut entries = BTreeMap::new();
        for i in [20u64, 30, 40] {
            entries.insert(i, entry(i as u8));
        }
        let good = encode(&k, 7, &entries);
        assert_eq!(salvage_min_floor(&good, &k), Some(40));
        // Header only.
        assert_eq!(salvage_min_floor(&good[..HEADER_LEN], &k), Some(7));
        // Cut inside the second entry: only the first one counts.
        assert_eq!(
            salvage_min_floor(&good[..HEADER_LEN + ENTRY_LEN + 10], &k),
            Some(20)
        );
        // Too short, another key, another version: nothing.
        assert_eq!(salvage_min_floor(&good[..HEADER_LEN - 1], &k), None);
        assert_eq!(salvage_min_floor(&good, &key(19, 7, 9)), None);
        let mut other_version = good.clone();
        other_version[7] = 3;
        assert_eq!(salvage_min_floor(&other_version, &k), None);
        // An inflated count does not read the checksum as an entry.
        let mut inflated = good.clone();
        inflated[104..108].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(salvage_min_floor(&inflated, &k), Some(40));
    }

    /// N3: something at the record path that is not a regular file is not a
    /// missing record. A dangling symlink reads as "not found" when followed.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_at_record_path_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let k = key(25, 7, 9);
        let path = dir.path().join(k.file_name());
        let target = elsewhere.path().join("record-moved-away");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(matches!(
            fs::read(&path),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        ));
        assert!(matches!(
            SignedHeightRecord::open(dir.path(), k),
            Err(RecordError::Unreadable { .. })
        ));
        // The link is still there and nothing was created behind it.
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!target.exists());
        // A link to an existing file is refused as well.
        fs::write(&target, b"x").unwrap();
        assert!(matches!(
            SignedHeightRecord::open(dir.path(), k),
            Err(RecordError::Unreadable { .. })
        ));
        assert_eq!(fs::read(&target).unwrap(), b"x");
        // With the link gone the record is simply missing.
        fs::remove_file(&path).unwrap();
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Missing);
    }

    /// N4: an intact record in a newer format is refused, not discarded.
    #[test]
    fn unknown_format_version_fails_open_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(26, 7, 9);
        let mut entries = BTreeMap::new();
        entries.insert(5, entry(5));
        let v2 = encode(&k, 0, &entries);
        let mut v3 = v2[..v2.len() - CHECKSUM_LEN].to_vec();
        v3[7] = 3;
        let sum = Sha256::digest(&v3);
        v3.extend_from_slice(&sum);
        assert_eq!(foreign_version(&v3), Some(3));
        assert_eq!(foreign_version(&v2), None);
        // A wrong checksum is damage, not another version.
        let mut damaged = v3.clone();
        damaged[20] ^= 1;
        assert_eq!(foreign_version(&damaged), None);

        let path = dir.path().join(k.file_name());
        fs::write(&path, &v3).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                SignedHeightRecord::open(dir.path(), k),
                Err(RecordError::UnsupportedVersion { found: 3, .. })
            ));
        }
        assert_eq!(fs::read(&path).unwrap(), v3);
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            2,
            "record and lock only"
        );
    }

    /// H1: a record that exists but cannot be read is not a lost record. The
    /// open fails, so there is no context to sign with, and the file survives.
    #[cfg(unix)]
    #[test]
    fn unreadable_record_fails_open_and_keeps_every_entry() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let k = key(7, 7, 9);
        {
            let mut r = open_with_floor(dir.path(), k, 999);
            for i in 1000..=1010 {
                r.auth(i, h(0xaa)).unwrap();
            }
        }
        let path = dir.path().join(k.file_name());
        let before = fs::read(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            // Running as root: mode bits do not make the file unreadable.
            return;
        }
        // Every attempt fails; none of them leaves a context that could sign
        // (before the fix the first packet at 1005 set the floor and 1006 was
        // then signed with a second hash).
        for _ in 0..2 {
            assert!(matches!(
                SignedHeightRecord::open(dir.path(), k),
                Err(RecordError::Unreadable { .. })
            ));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before, "record left untouched");
        let moved_aside = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
        assert!(!moved_aside);

        // Readable again: the whole record is back and still binds.
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.floor(), Floor::At(999));
        assert_eq!(r.entries.len(), 11);
        assert!(matches!(
            r.auth(1005, h(0xbb)),
            Err(RecordError::Equivocation { .. })
        ));
        assert!(matches!(
            r.auth(1006, h(0xbb)),
            Err(RecordError::Equivocation { .. })
        ));
        assert_eq!(
            r.auth(1006, h(0xaa)).unwrap(),
            Authorization::AlreadyRecorded
        );
        assert_eq!(r.auth(1011, h(0xbb)).unwrap(), Authorization::Recorded);
    }

    /// A read error that is not "not found" (here: a directory in the record's
    /// place) fails the open as well, and the failed open releases the record.
    #[test]
    fn non_notfound_read_error_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(12, 7, 9);
        let blocker = dir.path().join(k.file_name());
        fs::create_dir(&blocker).unwrap();
        assert!(matches!(
            SignedHeightRecord::open(dir.path(), k),
            Err(RecordError::Unreadable { .. })
        ));
        assert!(blocker.is_dir());
        fs::remove_dir(&blocker).unwrap();
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Missing);
        assert_eq!(r.floor(), Floor::Pending);
    }

    /// M2: a re-send is signed only for the identical message.
    #[test]
    fn same_hash_with_another_message_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(13, 7, 9);
        let mut r = open_with_floor(dir.path(), k, 0);
        assert_eq!(
            r.authorize(5, h(1), h(0x10)).unwrap(),
            Authorization::Recorded
        );
        assert_eq!(
            r.authorize(5, h(1), h(0x10)).unwrap(),
            Authorization::AlreadyRecorded
        );
        assert!(matches!(
            r.authorize(5, h(1), h(0x11)),
            Err(RecordError::MessageMismatch { height: 5, .. })
        ));
        assert!(
            RecordError::MessageMismatch {
                height: 5,
                block_hash: h(1)
            }
            .is_refusal()
        );
        drop(r);
        // The digest is durable.
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert!(matches!(
            r.authorize(5, h(1), h(0x11)),
            Err(RecordError::MessageMismatch { .. })
        ));
        assert_eq!(
            r.authorize(5, h(1), h(0x10)).unwrap(),
            Authorization::AlreadyRecorded
        );
    }

    /// M3: one key cannot be opened through two directories in one process.
    #[test]
    fn same_key_through_two_directories_is_refused() {
        let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let k = key(14, 7, 9);
        let mut ra = open_with_floor(dir_a.path(), k, 0);
        ra.auth(10, h(0xaa)).unwrap();
        assert!(matches!(
            SignedHeightRecord::open(dir_b.path(), k),
            Err(RecordError::InUse(_))
        ));
        // The refused open wrote no record in the second directory.
        assert!(!dir_b.path().join(k.file_name()).exists());
        drop(ra);
        SignedHeightRecord::open(dir_b.path(), k).unwrap();
    }

    /// M3: the lock file refuses a second holder. Another process is stood in
    /// for by a second open file description, which `flock` treats the same.
    #[test]
    fn lock_file_held_elsewhere_refuses_open() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(15, 7, 9);
        let lock_path = dir.path().join(format!("{}.lock", k.file_name()));
        let other = File::create(&lock_path).unwrap();
        assert!(file_lock::try_lock_exclusive(&other).unwrap());
        assert!(matches!(
            SignedHeightRecord::open(dir.path(), k),
            Err(RecordError::InUse(_))
        ));
        // Unlock, not just close: see `LockFile`.
        file_lock::unlock(&other).unwrap();
        drop(other);
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        // The record holds the lock for as long as it lives.
        let probe = File::open(&lock_path).unwrap();
        assert!(!file_lock::try_lock_exclusive(&probe).unwrap());
        drop(r);
        assert!(file_lock::try_lock_exclusive(&probe).unwrap());
    }

    /// L2: a relative directory is resolved once at open.
    #[test]
    fn paths_are_derived_from_the_canonical_directory() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(16, 7, 9);
        let dotted = dir.path().join("a").join("..").join("rec");
        fs::create_dir_all(dir.path().join("a")).unwrap();
        let r = SignedHeightRecord::open(&dotted, k).unwrap();
        let Backing::File {
            dir: d, path, tmp, ..
        } = &r.backing
        else {
            panic!("persistent record expected");
        };
        let canon = dir.path().join("rec").canonicalize().unwrap();
        assert_eq!(d, &canon);
        assert_eq!(path.parent(), Some(canon.as_path()));
        assert_eq!(tmp.parent(), Some(canon.as_path()));
    }

    /// A file in the unreleased version 1 layout is not read as version 2.
    #[test]
    fn version_1_file_is_handled_as_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(17, 7, 9);
        let mut v1 = Vec::new();
        v1.extend_from_slice(b"N42SHR\x00\x01");
        v1.extend_from_slice(&k.pubkey);
        v1.extend_from_slice(&k.chain_id.to_le_bytes());
        v1.extend_from_slice(k.genesis.as_slice());
        v1.extend_from_slice(&0u64.to_le_bytes());
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&5u64.to_le_bytes());
        v1.extend_from_slice(h(5).as_slice());
        let sum = Sha256::digest(&v1);
        v1.extend_from_slice(&sum);
        assert_eq!(decode(&v1, &k), Err("bad magic or version"));
        fs::write(dir.path().join(k.file_name()), &v1).unwrap();
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Corrupt);
        assert_eq!(r.floor(), Floor::Required { min: 0 });
    }

    #[test]
    fn decode_rejects_unordered_or_floor_entries() {
        let k = key(8, 7, 9);
        let mut entries = BTreeMap::new();
        entries.insert(5, entry(5));
        let ok = encode(&k, 4, &entries);
        assert_eq!(ok.len(), HEADER_LEN + ENTRY_LEN + CHECKSUM_LEN);
        assert_eq!(ENTRY_LEN, 72);
        assert_eq!(decode(&ok, &k).unwrap().1.get(&5), Some(&entry(5)));
        assert!(decode(&ok, &k).is_ok());
        // Entry at the floor.
        let bad = encode(&k, 5, &entries);
        assert_eq!(decode(&bad, &k), Err("heights not ascending above floor"));
        // Hand-built descending entries with a valid checksum.
        let mut body = ok[..ok.len() - CHECKSUM_LEN].to_vec();
        body[104..108].copy_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&3u64.to_le_bytes());
        body.extend_from_slice(h(3).as_slice());
        body.extend_from_slice(h(3).as_slice());
        let sum = Sha256::digest(&body);
        body.extend_from_slice(&sum);
        assert_eq!(decode(&body, &k), Err("heights not ascending above floor"));
    }

    #[test]
    fn write_is_atomic_temp_then_rename() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(9, 7, 9);
        let path = dir.path().join(k.file_name());
        let tmp = dir.path().join(format!("{}.tmp", k.file_name()));
        let mut r = open_with_floor(dir.path(), k, 0);
        r.auth(10, h(1)).unwrap();
        assert!(!tmp.exists(), "temp file renamed away");
        let before = fs::read(&path).unwrap();

        // Fault after the temp file is written and synced, before the rename:
        // the committed record is untouched and nothing is authorized.
        r.fail_before_rename = true;
        assert!(matches!(r.auth(11, h(2)), Err(RecordError::Io(_))));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(tmp.exists());
        // In-memory state rolled back too.
        assert_eq!(r.last_signed(), Some((10, h(1))));
        drop(r);

        // Reopen: the stale temp file is ignored and removed.
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert!(!tmp.exists());
        assert_eq!(r.last_signed(), Some((10, h(1))));
        // 11 was never released, so it may still be signed (once).
        assert_eq!(r.auth(11, h(3)).unwrap(), Authorization::Recorded);
        let only_record: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        // The record and its lock file; no temp file is left behind.
        assert_eq!(only_record.len(), 2);
    }

    #[test]
    fn pruning_raises_floor() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(10, 7, 9);
        let mut r = open_with_floor(dir.path(), k, 0);
        for i in 1..=(MAX_ENTRIES as u64 + 3) {
            r.auth(i, B256::with_last_byte(i as u8)).unwrap();
        }
        assert_eq!(r.entries.len(), MAX_ENTRIES);
        assert_eq!(r.floor(), Floor::At(3));
        assert!(matches!(
            r.auth(3, B256::with_last_byte(3)),
            Err(RecordError::BelowFloor { .. })
        ));
        drop(r);
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.floor(), Floor::At(3));
        assert_eq!(r.entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn ephemeral_record_starts_unbounded_but_refuses_equivocation() {
        let mut r = SignedHeightRecord::ephemeral(key(11, 7, 9));
        assert_eq!(r.auth(0, h(1)).unwrap(), Authorization::Recorded);
        assert_eq!(r.auth(0, h(1)).unwrap(), Authorization::AlreadyRecorded);
        assert!(r.auth(0, h(2)).is_err());
        assert!(r.set_restore_floor(5).is_err());
    }
}
