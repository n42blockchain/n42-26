//! Durable signed-height record (Light client proof v1, §5 rule 3 "No equivocation").
//!
//! The phone keeps, per `(device key, chain_id, genesis G)`, the block hash it
//! signed at each height above `signed_floor`. Before a receipt signature is
//! released the record is written durably (temp file, `fsync`, rename, `fsync`
//! of the directory). The policy is:
//!
//! - a height `<= signed_floor` is refused;
//! - a height that is already recorded is re-signed only for the same hash
//!   (idempotent re-send); a different hash there is refused;
//! - otherwise the height must be above the highest recorded height (the
//!   record is monotonic: an unsigned gap below the top is refused, never
//!   filled).
//!
//! A persistent record that is missing, unreadable or corrupt while the key
//! is present is the "restored key" case: the record never starts empty. The
//! floor is set once, either explicitly ([`SignedHeightRecord::set_restore_floor`])
//! or, failing that, to the height of the first verified block offered for
//! signing (that block is refused, and only later heights are signed).
//!
//! An ephemeral record (the legacy `n42_verifier_init`, which generates a new
//! random key on every start) lives only in memory: that key has never signed
//! anything before, so starting it empty is correct, and it cannot outlive the
//! process.

use alloy_primitives::B256;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tracing::{info, warn};

/// File magic: "N42SHR" + format version 1 (2 bytes, big-endian).
pub(crate) const RECORD_MAGIC: [u8; 8] = *b"N42SHR\x00\x01";

/// Domain separator for the record id.
pub(crate) const RECORD_ID_DOMAIN: &[u8] = b"N42/phone-signed-height-record/v1";

/// Maximum heights kept. Beyond this the oldest entry is pruned by raising
/// `signed_floor` to its height, which only ever refuses more.
pub(crate) const MAX_ENTRIES: usize = 1024;

const HEADER_LEN: usize = 8 + 48 + 8 + 32 + 8 + 4;
const ENTRY_LEN: usize = 8 + 32;
const CHECKSUM_LEN: usize = 32;

/// Record files currently open in this process; a second context on the same
/// file would race on it, so it is refused.
static OPEN_RECORDS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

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

/// The lower bound below which nothing is signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Floor {
    /// Ephemeral fresh key only: no floor.
    Unbounded,
    /// Restored key whose floor is not set yet: nothing is signed.
    Pending,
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
    Unreadable,
    Corrupt,
}

/// A granted signing authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authorization {
    /// New height recorded durably.
    Recorded,
    /// Same `(height, hash)` was recorded before: idempotent re-send.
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
    #[error("height {height} is below the last signed height {last} and was not signed")]
    NotMonotonic { height: u64, last: u64 },
    #[error("restored key: signed_floor set to {floor}; signing only above it")]
    FloorSetOnRestore { floor: u64 },
    #[error("signed_floor can only be set once, for a restored key")]
    FloorAlreadySet,
    #[error("record {0} is already open in this process")]
    InUse(String),
    #[error("record write failed: {0}")]
    Io(#[from] io::Error),
}

impl RecordError {
    /// Whether this is a policy refusal (as opposed to an I/O failure).
    pub(crate) fn is_refusal(&self) -> bool {
        !matches!(self, Self::Io(_) | Self::InUse(_) | Self::FloorAlreadySet)
    }
}

/// Removes the record id from [`OPEN_RECORDS`] on drop.
#[derive(Debug)]
struct OpenGuard(PathBuf);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let mut open = OPEN_RECORDS.lock().unwrap_or_else(|p| p.into_inner());
        open.remove(&self.0);
    }
}

#[derive(Debug)]
enum Backing {
    Memory,
    File {
        dir: PathBuf,
        path: PathBuf,
        tmp: PathBuf,
        _guard: OpenGuard,
    },
}

/// The signed-height record of one `(device key, chain_id, G)`.
#[derive(Debug)]
pub(crate) struct SignedHeightRecord {
    key: RecordKey,
    record_id: B256,
    floor: Floor,
    entries: BTreeMap<u64, B256>,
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
    /// A missing, unreadable or corrupt record yields [`Floor::Pending`]; a
    /// corrupt file is moved aside (`*.corrupt-<unix_ms>`) for inspection.
    pub(crate) fn open(dir: &Path, key: RecordKey) -> Result<Self, RecordError> {
        let record_id = key.record_id();
        fs::create_dir_all(dir)?;
        let name = key.file_name();
        let path = dir.canonicalize()?.join(&name);
        {
            let mut open = OPEN_RECORDS.lock().unwrap_or_else(|p| p.into_inner());
            if !open.insert(path.clone()) {
                return Err(RecordError::InUse(path.display().to_string()));
            }
        }
        let guard = OpenGuard(path.clone());
        let tmp = dir.join(format!("{name}.tmp"));

        let (floor, entries, load) = match fs::read(&path) {
            Ok(bytes) => match decode(&bytes, &key) {
                Ok((floor, entries)) => (Floor::At(floor), entries, LoadOutcome::Loaded),
                Err(reason) => {
                    warn!(%record_id, reason, "signed-height record corrupt; restored-key case");
                    let ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    let aside = dir.join(format!("{name}.corrupt-{ms}"));
                    if let Err(e) = fs::rename(&path, &aside) {
                        warn!(%record_id, error = %e, "could not move corrupt record aside");
                    }
                    (Floor::Pending, BTreeMap::new(), LoadOutcome::Corrupt)
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                info!(%record_id, "no signed-height record; restored-key case");
                (Floor::Pending, BTreeMap::new(), LoadOutcome::Missing)
            }
            Err(e) => {
                warn!(%record_id, error = %e, "signed-height record unreadable; restored-key case");
                (Floor::Pending, BTreeMap::new(), LoadOutcome::Unreadable)
            }
        };
        // A stale temp file is a write that never got renamed: never signed.
        let _ = fs::remove_file(&tmp);

        Ok(Self {
            key,
            record_id,
            floor,
            entries,
            backing: Backing::File {
                dir: dir.to_path_buf(),
                path,
                tmp,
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
        self.entries.last_key_value().map(|(h, b)| (*h, *b))
    }

    /// Sets `signed_floor` of a restored key, once, durably.
    pub(crate) fn set_restore_floor(&mut self, floor: u64) -> Result<(), RecordError> {
        if self.floor != Floor::Pending {
            return Err(RecordError::FloorAlreadySet);
        }
        self.floor = Floor::At(floor);
        if let Err(e) = self.persist() {
            self.floor = Floor::Pending;
            return Err(e.into());
        }
        info!(record_id = %self.record_id, floor, "signed_floor set for restored key");
        Ok(())
    }

    /// Decides whether `(height, hash)` may be signed and, if it is new,
    /// records it durably before returning. The caller signs only on `Ok`.
    pub(crate) fn authorize(
        &mut self,
        height: u64,
        hash: B256,
    ) -> Result<Authorization, RecordError> {
        match self.floor {
            Floor::Pending => {
                // Restored key without an explicit floor: the first verified
                // block is the highest height known; it becomes the floor.
                self.set_restore_floor(height)?;
                return Err(RecordError::FloorSetOnRestore { floor: height });
            }
            Floor::At(floor) if height <= floor => {
                return Err(RecordError::BelowFloor { height, floor });
            }
            _ => {}
        }
        if let Some(signed) = self.entries.get(&height) {
            return if *signed == hash {
                Ok(Authorization::AlreadyRecorded)
            } else {
                Err(RecordError::Equivocation {
                    height,
                    signed: *signed,
                    offered: hash,
                })
            };
        }
        if let Some((last, _)) = self.last_signed()
            && height < last
        {
            return Err(RecordError::NotMonotonic { height, last });
        }

        let prev_floor = self.floor;
        self.entries.insert(height, hash);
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
        let (floor, pending) = match self.floor {
            Floor::Unbounded => (None, false),
            Floor::Pending => (None, true),
            Floor::At(f) => (Some(f), false),
        };
        serde_json::json!({
            "record_id": format!("{:#x}", self.record_id),
            "persistent": matches!(self.backing, Backing::File { .. }),
            "load": self.load,
            "chain_id": self.key.chain_id,
            "genesis": format!("{:#x}", self.key.genesis),
            "signed_floor": floor,
            "floor_pending": pending,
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
/// magic 8 ‖ pubkey 48 ‖ chain_id u64 LE ‖ genesis 32 ‖ signed_floor u64 LE ‖ count u32 LE
/// ‖ count × (height u64 LE ‖ block_hash 32), heights strictly ascending, all > signed_floor
/// ‖ sha256(all preceding bytes) 32
/// ```
pub(crate) fn encode(key: &RecordKey, floor: u64, entries: &BTreeMap<u64, B256>) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + entries.len() * ENTRY_LEN + CHECKSUM_LEN);
    out.extend_from_slice(&RECORD_MAGIC);
    out.extend_from_slice(&key.pubkey);
    out.extend_from_slice(&key.chain_id.to_le_bytes());
    out.extend_from_slice(key.genesis.as_slice());
    out.extend_from_slice(&floor.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (h, b) in entries {
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(b.as_slice());
    }
    let sum = Sha256::digest(&out);
    out.extend_from_slice(&sum);
    out
}

/// Parses and validates a record against `key`.
pub(crate) fn decode(
    bytes: &[u8],
    key: &RecordKey,
) -> Result<(u64, BTreeMap<u64, B256>), &'static str> {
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
        entries.insert(h, B256::from_slice(&body[o + 8..o + ENTRY_LEN]));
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
            r.authorize(10, h(1)),
            Err(RecordError::BelowFloor { .. })
        ));
        assert_eq!(r.authorize(11, h(1)).unwrap(), Authorization::Recorded);
        assert_eq!(r.authorize(13, h(3)).unwrap(), Authorization::Recorded);
        assert_eq!(
            r.authorize(11, h(1)).unwrap(),
            Authorization::AlreadyRecorded
        );
        assert!(matches!(
            r.authorize(13, h(4)),
            Err(RecordError::Equivocation { .. })
        ));
        // Unsigned gap below the top is refused (monotonic).
        assert!(matches!(
            r.authorize(12, h(2)),
            Err(RecordError::NotMonotonic { .. })
        ));
        assert_eq!(r.authorize(14, h(4)).unwrap(), Authorization::Recorded);
    }

    #[test]
    fn record_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(1, 7, 9);
        {
            let mut r = open_with_floor(dir.path(), k, 0);
            r.authorize(5, h(5)).unwrap();
        }
        let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.floor(), Floor::At(0));
        assert_eq!(r.last_signed(), Some((5, h(5))));
        assert!(r.authorize(5, h(6)).is_err());
        assert!(r.authorize(4, h(4)).is_err());
    }

    /// Child half of the crash test: record, then die before any send.
    fn crash_child(dir: &Path) -> ! {
        let mut r = open_with_floor(dir, key(2, 7, 9), 100);
        assert_eq!(r.authorize(101, h(0xaa)).unwrap(), Authorization::Recorded);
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

        let mut r = SignedHeightRecord::open(dir.path(), key(2, 7, 9)).unwrap();
        assert_eq!(r.load, LoadOutcome::Loaded);
        assert_eq!(r.last_signed(), Some((101, h(0xaa))));
        // Idempotent re-send of the same (height, hash).
        assert_eq!(
            r.authorize(101, h(0xaa)).unwrap(),
            Authorization::AlreadyRecorded
        );
        // A different hash at that height is refused.
        assert!(matches!(
            r.authorize(101, h(0xbb)),
            Err(RecordError::Equivocation { .. })
        ));
        assert_eq!(r.authorize(102, h(0xbb)).unwrap(), Authorization::Recorded);
    }

    #[test]
    fn second_key_and_second_chain_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let a = key(1, 7, 9);
        let b_key = key(2, 7, 9);
        let b_chain = key(1, 8, 9);
        let b_genesis = key(1, 7, 10);
        let ids: HashSet<_> = [a, b_key, b_chain, b_genesis]
            .iter()
            .map(RecordKey::record_id)
            .collect();
        assert_eq!(ids.len(), 4);

        let mut ra = open_with_floor(dir.path(), a, 0);
        ra.authorize(50, h(1)).unwrap();
        for other in [b_key, b_chain, b_genesis] {
            // The other record starts in the restored-key state: it neither
            // shares nor resets record a.
            let mut ro = SignedHeightRecord::open(dir.path(), other).unwrap();
            assert_eq!(ro.load, LoadOutcome::Missing);
            assert_eq!(ro.floor(), Floor::Pending);
            ro.set_restore_floor(0).unwrap();
            assert_eq!(ro.authorize(50, h(2)).unwrap(), Authorization::Recorded);
            ro.authorize(60, h(2)).unwrap();
        }
        drop(ra);
        let mut ra = SignedHeightRecord::open(dir.path(), a).unwrap();
        assert_eq!(ra.last_signed(), Some((50, h(1))));
        assert!(ra.authorize(50, h(2)).is_err());
        // A record file copied under another key's name is rejected as corrupt.
        drop(ra);
        fs::copy(
            dir.path().join(a.file_name()),
            dir.path().join(b_key.file_name()),
        )
        .unwrap();
        let rb = SignedHeightRecord::open(dir.path(), b_key).unwrap();
        assert_eq!(rb.load, LoadOutcome::Corrupt);
        assert_eq!(rb.floor(), Floor::Pending);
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
            r.authorize(200, h(1)),
            Err(RecordError::FloorSetOnRestore { floor: 200 })
        ));
        assert_eq!(r.floor(), Floor::At(200));
        assert!(r.authorize(200, h(1)).is_err());
        assert!(r.authorize(150, h(1)).is_err());
        assert!(matches!(
            r.set_restore_floor(10),
            Err(RecordError::FloorAlreadySet)
        ));
        assert_eq!(r.authorize(201, h(1)).unwrap(), Authorization::Recorded);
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
        assert!(r.authorize(300, h(1)).is_err());
        assert_eq!(r.authorize(301, h(1)).unwrap(), Authorization::Recorded);
    }

    #[test]
    fn corrupt_record_is_restored_key_case() {
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, Damage); 4] = [
            ("bit flip", |b| b[60] ^= 1),
            ("truncated", |b| b.truncate(b.len() - 1)),
            ("empty", |b| b.clear()),
            ("garbage", |b| *b = vec![0xff; 300]),
        ];
        for (name, damage) in cases {
            let dir = tempfile::tempdir().unwrap();
            let k = key(6, 7, 9);
            {
                let mut r = open_with_floor(dir.path(), k, 0);
                r.authorize(400, h(1)).unwrap();
            }
            let path = dir.path().join(k.file_name());
            let mut bytes = fs::read(&path).unwrap();
            damage(&mut bytes);
            fs::write(&path, &bytes).unwrap();

            let mut r = SignedHeightRecord::open(dir.path(), k).unwrap();
            assert_eq!(r.load, LoadOutcome::Corrupt, "{name}");
            assert_eq!(r.floor(), Floor::Pending, "{name}");
            // Moved aside, never silently reused or overwritten in place.
            assert!(!path.exists(), "{name}");
            let aside = fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
            assert!(aside, "{name}");
            // Never starts empty: the first block sets the floor and is refused.
            assert!(r.authorize(401, h(2)).is_err(), "{name}");
            assert!(r.authorize(400, h(2)).is_err(), "{name}");
            assert_eq!(r.authorize(402, h(2)).unwrap(), Authorization::Recorded);
        }
    }

    #[test]
    fn unreadable_record_is_restored_key_case() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(7, 7, 9);
        // A directory where the record file should be: read fails, not NotFound.
        fs::create_dir(dir.path().join(k.file_name())).unwrap();
        let r = SignedHeightRecord::open(dir.path(), k).unwrap();
        assert_eq!(r.load, LoadOutcome::Unreadable);
        assert_eq!(r.floor(), Floor::Pending);
    }

    #[test]
    fn decode_rejects_unordered_or_floor_entries() {
        let k = key(8, 7, 9);
        let mut entries = BTreeMap::new();
        entries.insert(5, h(5));
        let ok = encode(&k, 4, &entries);
        assert!(decode(&ok, &k).is_ok());
        // Entry at the floor.
        let bad = encode(&k, 5, &entries);
        assert_eq!(decode(&bad, &k), Err("heights not ascending above floor"));
        // Hand-built descending entries with a valid checksum.
        let mut body = ok[..ok.len() - CHECKSUM_LEN].to_vec();
        body[104..108].copy_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&3u64.to_le_bytes());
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
        r.authorize(10, h(1)).unwrap();
        assert!(!tmp.exists(), "temp file renamed away");
        let before = fs::read(&path).unwrap();

        // Fault after the temp file is written and synced, before the rename:
        // the committed record is untouched and nothing is authorized.
        r.fail_before_rename = true;
        assert!(matches!(r.authorize(11, h(2)), Err(RecordError::Io(_))));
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
        assert_eq!(r.authorize(11, h(3)).unwrap(), Authorization::Recorded);
        let only_record: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(only_record.len(), 1);
    }

    #[test]
    fn pruning_raises_floor() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(10, 7, 9);
        let mut r = open_with_floor(dir.path(), k, 0);
        for i in 1..=(MAX_ENTRIES as u64 + 3) {
            r.authorize(i, B256::with_last_byte(i as u8)).unwrap();
        }
        assert_eq!(r.entries.len(), MAX_ENTRIES);
        assert_eq!(r.floor(), Floor::At(3));
        assert!(matches!(
            r.authorize(3, B256::with_last_byte(3)),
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
        assert_eq!(r.authorize(0, h(1)).unwrap(), Authorization::Recorded);
        assert_eq!(
            r.authorize(0, h(1)).unwrap(),
            Authorization::AlreadyRecorded
        );
        assert!(r.authorize(0, h(2)).is_err());
        assert!(r.set_restore_floor(5).is_err());
    }
}
