//! Firewood-style persistence: in-memory JMT + periodic background snapshots.
//!
//! P0 prototype validating the "internal nodes fully in-memory, no per-update
//! SSD IO" direction from the QMDB/NOMT gap analysis. The tree runs entirely on
//! [`MemTreeStore`] — every internal/leaf node lives in RAM, so Merkleization
//! performs **zero** disk IO on the hot path (contrast with [`crate::DiskTreeStore`],
//! which persists every node to MDBX and pointer-chases on reads). Durability
//! comes from value-level snapshots flushed every `snapshot_interval` versions,
//! optionally on a background thread so the apply path is never blocked on IO.
//!
//! ## Limitation (P0 scope)
//!
//! Crash-recovery granularity == snapshot interval: versions applied after the
//! last successful snapshot are lost on crash. Production durability needs a
//! write-ahead log of `StateDiff`s between snapshots to close this gap (tracked
//! as a follow-up in the gap-analysis devlog). This prototype exists to measure
//! the upper-bound speedup of eliminating node SSD IO, not to provide
//! production-grade durability.

use crate::snapshot::{sync_parent_directory, write_snapshot_bytes};
use crate::twig::TwigState;

use alloy_primitives::B256;
use n42_execution::state_diff::StateDiff;
use n42_twig_core::TwigSnapshot;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use tracing::debug;

/// Read all `(version, StateDiff)` records from a WAL file (empty if absent).
///
/// Record format: `[version: u64 LE][len: u32 LE][bincode(StateDiff): len]`.
///
/// A *truncated trailing* record (a crash mid-append whose declared length runs
/// past EOF) is tolerated — every complete record before it is durable. But a
/// record whose bytes are fully present yet fail to decode is *interior*
/// corruption: it is an error, not a truncation, because silently `break`ing
/// there would discard every later, fully durable record (F1a). The append path
/// rolls back a partial write so this pathological "partial followed by valid"
/// layout should never be produced in the first place; failing loud here is the
/// backstop for on-disk corruption the append path could not have prevented.
fn read_wal_entries(path: &Path) -> eyre::Result<Vec<(u64, StateDiff)>> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(eyre::eyre!(
                "failed to read WAL {}: {error}",
                path.display()
            ));
        }
    };
    let mut entries = Vec::new();
    let mut off = 0usize;
    while off + 12 <= data.len() {
        let version = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        let len = u32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap()) as usize;
        let start = off + 12;
        let Some(end) = start.checked_add(len) else {
            return Err(eyre::eyre!(
                "WAL record length overflows address space at offset {off}: {len}"
            ));
        };
        if end > data.len() {
            break; // truncated trailing record — tolerate
        }
        match bincode::deserialize::<StateDiff>(&data[start..end]) {
            Ok(diff) => entries.push((version, diff)),
            Err(e) => {
                return Err(eyre::eyre!(
                    "WAL record at offset {off} (version {version}, len {len}) is fully present but \
                     does not decode: {e}; refusing to silently drop later durable records"
                ));
            }
        }
        off = end;
    }

    // Recovery must remove a truncated header/body before reopening the file
    // in append mode. Merely ignoring it leaves the write cursor after the
    // corrupt bytes, so the next valid record is appended behind the fragment
    // and becomes unreachable on the following restart (F1a).
    if off < data.len() {
        let wal = OpenOptions::new().write(true).open(path).map_err(|error| {
            eyre::eyre!(
                "failed to open WAL {} for truncated-tail repair: {error}",
                path.display()
            )
        })?;
        wal.set_len(off as u64).map_err(|error| {
            eyre::eyre!(
                "failed to truncate WAL {} to valid offset {off}: {error}",
                path.display()
            )
        })?;
        wal.sync_data().map_err(|error| {
            eyre::eyre!(
                "failed to sync repaired WAL {} at offset {off}: {error}",
                path.display()
            )
        })?;
        tracing::warn!(
            target: "n42::jmt",
            path = %path.display(),
            valid_bytes = off,
            removed_bytes = data.len() - off,
            "repaired truncated WAL tail before reopening for append"
        );
    }
    Ok(entries)
}

/// Durably truncate a WAL while its append-only handle remains open, then
/// replace that handle with a fresh append handle.
///
/// Truncating through `wal.set_len(0)` is not portable to Windows: an
/// append-only handle has `FILE_APPEND_DATA`, while `SetEndOfFile` requires
/// `FILE_WRITE_DATA`. Rust's default Windows share mode allows a separate
/// write handle to truncate the same file without first invalidating `wal`.
fn truncate_wal_for_checkpoint(wal: &mut File, wal_path: &Path) -> std::io::Result<()> {
    let truncating = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(wal_path)?;
    // A checkpoint is not complete until both the replacement snapshot and
    // the WAL length change are durable. Closing alone only flushes userspace
    // state; it does not provide the fsync guarantee promised by `flush()`.
    truncating.sync_data()?;
    drop(truncating);

    let append = OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal_path)?;
    *wal = append;
    Ok(())
}

fn twig_snapshot_entry_count(snapshot: &TwigSnapshot) -> usize {
    snapshot.shards.iter().map(|s| s.entries.len()).sum()
}

fn save_twig_snapshot(path: &Path, snapshot: &TwigSnapshot) -> eyre::Result<()> {
    let start = std::time::Instant::now();

    let raw = bincode::serialize(snapshot)?;
    let compressed = zstd::bulk::compress(&raw, 3)?;
    write_snapshot_bytes(path, &compressed)?;

    let elapsed_ms = start.elapsed().as_millis();
    tracing::info!(
        target: "n42::jmt",
        version = snapshot.version,
        entries = twig_snapshot_entry_count(snapshot),
        raw_kb = raw.len() / 1024,
        compressed_kb = compressed.len() / 1024,
        elapsed_ms,
        path = %path.display(),
        "Twig snapshot saved"
    );
    Ok(())
}

fn load_twig_snapshot(path: &Path) -> eyre::Result<Option<TwigSnapshot>> {
    if !path.exists() {
        return Ok(None);
    }

    let start = std::time::Instant::now();
    let compressed = std::fs::read(path)?;
    let raw = zstd::stream::decode_all(&compressed[..])?;
    let snapshot: TwigSnapshot = bincode::deserialize(&raw)?;
    let elapsed_ms = start.elapsed().as_millis();

    tracing::info!(
        target: "n42::jmt",
        version = snapshot.version,
        entries = twig_snapshot_entry_count(&snapshot),
        elapsed_ms,
        path = %path.display(),
        "Twig snapshot loaded"
    );
    Ok(Some(snapshot))
}

/// In-memory [`TwigState`] with snapshot + write-ahead-log durability.
///
/// Every committed block is appended to a durable WAL before in-memory mutation,
/// periodic snapshots checkpoint the full append-slot history, and recovery
/// replays only strictly contiguous WAL records newer than the snapshot.
pub struct PersistentTwig {
    inner: TwigState,
    snapshot_path: PathBuf,
    wal: File,
    snapshot_interval: u64,
    last_snapshot_version: u64,
    pending_flush: Option<JoinHandle<eyre::Result<()>>>,
    /// Set once a WAL append or apply fails: the sink is poisoned and refuses
    /// every further apply, so it can never silently produce a root that has
    /// diverged from healthy nodes (F1a/F1b). Carries the failing version +
    /// cause for diagnostics.
    poisoned: Option<String>,
    /// Whether any state was restored from a snapshot or WAL on open (F6). The
    /// caller uses this to skip idempotency-breaking genesis reseeding even when
    /// the restored version is still 0 (genesis seeding does not bump version).
    restored_from_disk: bool,
}

impl PersistentTwig {
    /// Open a persistent twig state tree, restoring from snapshot + WAL if present.
    pub fn open(snapshot_path: impl AsRef<Path>, snapshot_interval: u64) -> eyre::Result<Self> {
        let snapshot_path = snapshot_path.as_ref().to_path_buf();
        let wal_path = snapshot_path.with_extension("wal");
        let (mut inner, last_snapshot_version, snapshot_present) =
            match load_twig_snapshot(&snapshot_path)? {
                Some(snap) => {
                    let version = snap.version;
                    (TwigState::try_from_snapshot(&snap)?, version, true)
                }
                None => (TwigState::new(), 0, false),
            };

        let mut replayed = 0u64;
        for (version, diff) in read_wal_entries(&wal_path)? {
            let expected = inner.version() + 1;
            if version < expected {
                continue;
            }
            if version != expected {
                return Err(eyre::eyre!(
                    "Twig WAL is non-contiguous: expected version {expected}, found {version}; \
                     refusing to replay to avoid silent state corruption"
                ));
            }
            inner.apply_diff(&diff)?;
            replayed += 1;
        }
        if replayed > 0 {
            tracing::info!(
                target: "n42::jmt",
                replayed,
                version = inner.version(),
                "replayed Twig WAL on open"
            );
        }

        // F3: the restored tree's live counters must agree; a mismatch means a
        // lost/duplicated leaf in the snapshot or WAL replay. Fail loud rather
        // than serve a silently diverged root.
        if let Err(e) = inner.check_consistency() {
            return Err(eyre::eyre!("twig consistency check failed on open: {e}"));
        }

        let wal = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&wal_path)?;
        sync_parent_directory(&wal_path)?;

        Ok(Self {
            inner,
            snapshot_path,
            wal,
            snapshot_interval: snapshot_interval.max(1),
            last_snapshot_version,
            pending_flush: None,
            poisoned: None,
            restored_from_disk: snapshot_present || replayed > 0,
        })
    }

    /// Current global version.
    pub fn version(&self) -> u64 {
        self.inner.version()
    }

    /// Whether the sink has been poisoned by a WAL/apply failure.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.is_some()
    }

    /// The reason this sink was poisoned, if any.
    pub fn poison_reason(&self) -> Option<&str> {
        self.poisoned.as_deref()
    }

    /// Whether any state was restored from a snapshot or WAL on open. When true,
    /// the caller must NOT reseed genesis even at version 0 (F6): re-`set`ting an
    /// existing key in the append-slot model deactivates the old slot and
    /// appends a new one, producing a different root than an un-restarted node.
    pub fn restored_from_disk(&self) -> bool {
        self.restored_from_disk
    }

    /// Combined root hash across all twig shards.
    pub fn root_hash(&mut self) -> B256 {
        self.inner.root()
    }

    /// Total twigs across all shards — see [`n42_twig_core::ShardedTwig::twig_count`].
    pub fn twig_count(&self) -> usize {
        self.inner.twig_count()
    }

    /// Borrow the underlying in-memory twig state tree.
    pub fn inner(&self) -> &TwigState {
        &self.inner
    }

    /// Mutable access to the underlying tree, for genesis seeding at version 0 only.
    pub fn inner_mut(&mut self) -> &mut TwigState {
        &mut self.inner
    }

    /// The version most recently persisted to a snapshot.
    pub fn last_snapshot_version(&self) -> u64 {
        self.last_snapshot_version
    }

    /// Apply a `StateDiff`, triggering a durable checkpoint on snapshot interval.
    pub fn apply_diff(&mut self, diff: &StateDiff) -> eyre::Result<(u64, B256)> {
        // Once poisoned, refuse without touching the WAL or memory. The twig
        // root is a function of append history, so a silent continue after a
        // failed step diverges the root from every healthy node permanently.
        if let Some(reason) = &self.poisoned {
            return Err(eyre::eyre!(
                "Twig sink is poisoned, refusing apply: {reason}"
            ));
        }
        self.join_pending()?;
        let next_version = self.inner.version() + 1;
        if let Err(e) = self.append_wal(next_version, diff) {
            // WAL append is the only fallible step before memory mutation; on
            // failure poison rather than continue, so block N+1 can never be
            // applied as version N and drift the version→block mapping (F1b).
            let reason = format!("WAL append failed at version {next_version}: {e}");
            self.poisoned = Some(reason.clone());
            return Err(eyre::eyre!(reason));
        }
        let (version, root) = match self.inner.apply_diff(diff) {
            Ok(vr) => vr,
            Err(e) => {
                // A read-miss (F5) or other apply error must poison the sink,
                // not silently continue with a diverged root. The WAL record is
                // already durable (a valid block diff); a clean replay from a
                // good snapshot may still apply it, so this halts only the
                // current session rather than corrupting persisted state.
                let reason = format!("state-tree apply failed at version {next_version}: {e}");
                self.poisoned = Some(reason.clone());
                return Err(eyre::eyre!(reason));
            }
        };
        debug_assert_eq!(version, next_version);
        if version.saturating_sub(self.last_snapshot_version) >= self.snapshot_interval {
            self.flush()?;
        }
        Ok((version, root))
    }

    /// Append a `(version, diff)` record to the WAL, rolling the file back to the
    /// previous record boundary on any write/sync error so a partial record can
    /// never be followed by a later append (F1a).
    fn append_wal(&mut self, version: u64, diff: &StateDiff) -> eyre::Result<()> {
        let bytes = bincode::serialize(diff)?;
        let prev_len = self.wal.metadata()?.len();
        match Self::write_wal_record(&mut self.wal, version, &bytes) {
            Ok(()) => Ok(()),
            Err(e) => match self
                .wal
                .set_len(prev_len)
                .and_then(|()| self.wal.sync_data())
            {
                Ok(()) => Err(eyre::eyre!(
                    "WAL append failed at version {version}, rolled back to {prev_len} bytes: {e}"
                )),
                Err(re) => Err(eyre::eyre!(
                    "WAL append failed at version {version} and rollback failed ({re}); \
                     a partial record may remain: {e}"
                )),
            },
        }
    }

    /// Write one `[version][len][bincode(diff)]` record and fsync it. A free
    /// function so `append_wal` can hold the rollback borrow of `self.wal`.
    fn write_wal_record(wal: &mut File, version: u64, bytes: &[u8]) -> std::io::Result<()> {
        let len = u32::try_from(bytes.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("WAL record is too large: {} bytes", bytes.len()),
            )
        })?;
        wal.write_all(&version.to_le_bytes())?;
        wal.write_all(&len.to_le_bytes())?;
        wal.write_all(bytes)?;
        wal.sync_data()
    }

    fn truncate_wal(&mut self) -> eyre::Result<()> {
        let wal_path = self.snapshot_path.with_extension("wal");
        truncate_wal_for_checkpoint(&mut self.wal, &wal_path).map_err(Into::into)
    }

    /// Synchronous snapshot flush: durably writes snapshot, then truncates WAL.
    pub fn flush(&mut self) -> eyre::Result<()> {
        if let Some(reason) = &self.poisoned {
            return Err(eyre::eyre!(
                "Twig sink is poisoned, refusing checkpoint/WAL truncation: {reason}"
            ));
        }
        self.join_pending()?;
        let snapshot = self.inner.snapshot();
        let version = snapshot.version;
        if let Err(error) =
            save_twig_snapshot(&self.snapshot_path, &snapshot).and_then(|()| self.truncate_wal())
        {
            let reason = format!("Twig checkpoint failed at version {version}: {error}");
            self.poisoned = Some(reason.clone());
            return Err(eyre::eyre!(reason));
        }
        self.last_snapshot_version = version;
        Ok(())
    }

    /// Background snapshot flush: serialization + IO off the apply path.
    ///
    /// It does not truncate the WAL because the snapshot is not yet durable when the
    /// method returns.
    pub fn flush_background(&mut self) -> eyre::Result<()> {
        if let Some(reason) = &self.poisoned {
            return Err(eyre::eyre!(
                "Twig sink is poisoned, refusing background checkpoint: {reason}"
            ));
        }
        self.join_pending()?;
        let snapshot = self.inner.snapshot();
        self.last_snapshot_version = snapshot.version;
        let path = self.snapshot_path.clone();
        debug!(
            target: "n42::jmt",
            version = snapshot.version,
            entries = twig_snapshot_entry_count(&snapshot),
            "spawning background Twig snapshot flush"
        );
        self.pending_flush = Some(std::thread::spawn(move || {
            save_twig_snapshot(&path, &snapshot)
        }));
        Ok(())
    }

    /// Wait for any in-flight background flush, propagating its result.
    pub fn join_pending(&mut self) -> eyre::Result<()> {
        if let Some(handle) = self.pending_flush.take()
            && let Err(error) = handle
                .join()
                .map_err(|_| eyre::eyre!("snapshot flush thread panicked"))
                .and_then(|result| result)
        {
            let reason = format!("Twig background checkpoint failed: {error}");
            self.poisoned = Some(reason.clone());
            return Err(eyre::eyre!(reason));
        }
        Ok(())
    }

    /// Test-only: swap the WAL handle for a read-only one so the next append
    /// deterministically fails, exercising the F1a rollback + F1b poison path.
    #[cfg(test)]
    pub(crate) fn break_wal_handle_for_test(&mut self) {
        let wal_path = self.snapshot_path.with_extension("wal");
        self.wal = OpenOptions::new()
            .read(true)
            .open(wal_path)
            .expect("reopen WAL read-only");
    }
}

impl Drop for PersistentTwig {
    fn drop(&mut self) {
        let _ = self.join_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, U256};
    use n42_execution::state_diff::{AccountChangeType, AccountDiff, ValueChange};
    use std::collections::BTreeMap;

    fn make_diff(n: usize) -> StateDiff {
        let mut accounts = BTreeMap::new();
        for i in 0..n {
            accounts.insert(
                Address::with_last_byte(i as u8),
                AccountDiff {
                    change_type: AccountChangeType::Created,
                    balance: Some(ValueChange::new(U256::ZERO, U256::from(1000 + i as u64))),
                    nonce: Some(ValueChange::new(0, 1)),
                    code_change: None,
                    storage: BTreeMap::new(),
                },
            );
        }
        StateDiff { accounts }
    }

    #[test]
    fn twig_wal_recovers_unsnapshotted_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");

        let (root, version) = {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            twig.apply_diff(&make_diff(50)).unwrap();
            twig.apply_diff(&make_diff(30)).unwrap();
            twig.apply_diff(&make_diff(10)).unwrap();
            assert_eq!(
                twig.last_snapshot_version(),
                0,
                "no snapshot should have fired"
            );
            (twig.root_hash(), twig.version())
        };

        let mut reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(
            reopened.version(),
            version,
            "WAL must recover every committed block"
        );
        assert_eq!(reopened.root_hash(), root);
    }

    #[test]
    fn twig_wal_truncated_after_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");
        let wal = path.with_extension("wal");

        let mut twig = PersistentTwig::open(&path, 2).unwrap();
        twig.apply_diff(&make_diff(10)).unwrap();
        twig.apply_diff(&make_diff(10)).unwrap();
        assert_eq!(twig.last_snapshot_version(), 2);
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "WAL must be empty after a checkpoint");

        // Mirror the SBMT regression on the production-default QMDB/Twig sink.
        twig.apply_diff(&make_diff(11)).unwrap(); // version 3 → WAL append
        assert!(
            std::fs::metadata(&wal).unwrap().len() > 0,
            "the reopened WAL handle must accept the next record"
        );
        twig.apply_diff(&make_diff(12)).unwrap(); // version 4 → checkpoint again
        assert_eq!(twig.last_snapshot_version(), 4);
        assert_eq!(
            std::fs::metadata(&wal).unwrap().len(),
            0,
            "a repeated checkpoint must truncate the WAL again"
        );

        let root = twig.root_hash();
        drop(twig);
        let mut reopened = PersistentTwig::open(&path, 2).unwrap();
        assert_eq!(reopened.version(), 4);
        assert_eq!(reopened.root_hash(), root);
    }

    #[test]
    fn twig_apply_flush_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");

        let (root, version) = {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            twig.apply_diff(&make_diff(100)).unwrap();
            twig.apply_diff(&make_diff(40)).unwrap();
            let root = twig.root_hash();
            let version = twig.version();
            twig.flush().unwrap();
            assert_eq!(twig.last_snapshot_version(), version);
            (root, version)
        };

        let mut reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(reopened.version(), version);
        assert_eq!(reopened.root_hash(), root);
    }

    #[test]
    fn twig_genesis_seed_snapshot_baseline_survives_wal_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");

        let (root, version) = {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            twig.inner_mut().seed_genesis_account(
                Address::with_last_byte(0x42),
                U256::from(1_000_000u64),
                7,
                B256::ZERO,
                std::iter::empty::<(U256, U256)>(),
            );
            twig.flush().unwrap();
            assert_eq!(twig.last_snapshot_version(), 0);

            twig.apply_diff(&make_diff(25)).unwrap();
            (twig.root_hash(), twig.version())
        };

        let mut reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(reopened.version(), version);
        assert_eq!(reopened.root_hash(), root);
    }

    /// Build a raw WAL byte stream from `(version, StateDiff)` records for the
    /// corruption tests (mirrors `append_wal`'s on-disk format).
    fn encode_wal_records(records: &[(u64, StateDiff)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (version, diff) in records {
            let body = bincode::serialize(diff).unwrap();
            bytes.extend_from_slice(&version.to_le_bytes());
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
        }
        bytes
    }

    /// F1a: a truncated trailing record (crash mid-append) is tolerated — every
    /// complete record before it still replays.
    #[test]
    fn wal_truncated_trailing_record_is_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");
        let wal_path = path.with_extension("wal");

        let mut bytes = encode_wal_records(&[(1, make_diff(3)), (2, make_diff(4))]);
        // Truncated trailing record: header claims len=100 but only 10 body bytes.
        bytes.extend_from_slice(&3u64.to_le_bytes());
        bytes.extend_from_slice(&100u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 10]);
        std::fs::write(&wal_path, &bytes).unwrap();

        let mut reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(
            reopened.version(),
            2,
            "both complete records must replay; the truncated tail is dropped"
        );
        assert!(
            std::fs::metadata(&wal_path).unwrap().len() < bytes.len() as u64,
            "open must physically truncate the ignored tail before append"
        );
        reopened.apply_diff(&make_diff(5)).unwrap();
        drop(reopened);

        let reopened_again = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(
            reopened_again.version(),
            3,
            "a valid record appended after crash repair must survive the next restart"
        );
    }

    /// F1a: a record whose bytes are fully present but do not decode is interior
    /// corruption — `open` must fail loud rather than silently drop later records.
    #[test]
    fn wal_interior_corruption_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");
        let wal_path = path.with_extension("wal");

        let mut bytes = encode_wal_records(&[(1, make_diff(3))]);
        // A fully-present but undecodable record (huge bincode map length → EOF).
        let garbage = vec![0xFFu8; 32];
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&(garbage.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&garbage);
        std::fs::write(&wal_path, &bytes).unwrap();

        let err = match PersistentTwig::open(&path, u64::MAX) {
            Ok(_) => panic!("interior WAL corruption must fail open, not succeed"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("does not decode"),
            "interior WAL corruption must fail loud, got: {err}"
        );
    }

    /// F1b: a WAL append failure poisons the sink; memory does not advance and
    /// every later apply fails fast without touching the WAL or the tree.
    #[test]
    fn twig_apply_failure_poisons_sink_and_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");
        let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
        twig.apply_diff(&make_diff(5)).unwrap();
        let version_before = twig.version();
        let root_before = twig.root_hash();
        assert!(!twig.is_poisoned());

        twig.break_wal_handle_for_test();
        let err = twig.apply_diff(&make_diff(5)).unwrap_err();
        assert!(
            err.to_string().contains("WAL append failed"),
            "the first failure should be a WAL append error: {err}"
        );
        assert!(twig.is_poisoned(), "a WAL failure must poison the sink");
        assert_eq!(
            twig.version(),
            version_before,
            "memory must not advance past a non-durable block"
        );

        let err2 = twig.apply_diff(&make_diff(5)).unwrap_err();
        assert!(
            err2.to_string().contains("poisoned"),
            "further applies must fail fast: {err2}"
        );
        assert_eq!(twig.version(), version_before);
        assert!(
            twig.flush().unwrap_err().to_string().contains("poisoned"),
            "a poisoned sink must not checkpoint or mutate its WAL"
        );
        drop(twig);

        let mut reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(
            reopened.version(),
            version_before,
            "restart must recover exactly the last durable version"
        );
        assert_eq!(
            reopened.root_hash(),
            root_before,
            "failed staged diff must not appear in the recovered root"
        );
    }

    #[test]
    fn twig_checkpoint_failure_poisons_but_wal_recovers_the_applied_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");
        let tmp_path = path.with_extension("tmp");
        let mut twig = PersistentTwig::open(&path, 1).unwrap();

        // Block the atomic snapshot temp file with a directory. The WAL append
        // and in-memory mutation succeed, then checkpoint creation fails.
        std::fs::create_dir(&tmp_path).unwrap();
        let error = twig.apply_diff(&make_diff(5)).unwrap_err();
        assert!(error.to_string().contains("checkpoint failed"));
        assert!(twig.is_poisoned());
        assert_eq!(twig.version(), 1, "the durable WAL-backed apply occurred");
        assert_eq!(twig.last_snapshot_version(), 0);
        assert!(
            twig.apply_diff(&make_diff(1))
                .unwrap_err()
                .to_string()
                .contains("poisoned")
        );
        drop(twig);

        std::fs::remove_dir(&tmp_path).unwrap();
        let reopened = PersistentTwig::open(&path, u64::MAX).unwrap();
        assert_eq!(
            reopened.version(),
            1,
            "restart must replay the durable diff whose checkpoint failed"
        );
    }

    /// F6: after a restart-before-first-block, a restored twig must NOT reseed
    /// genesis. The guard keeps the append-ordered root identical; the same test
    /// shows that reseeding a restored tree WOULD change the root (the bug).
    #[test]
    fn twig_genesis_reseed_guard_keeps_root_stable_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twig.snapshot");

        let seed = |twig: &mut PersistentTwig| {
            twig.inner_mut().seed_genesis_account(
                Address::with_last_byte(0x42),
                U256::from(1_000_000u64),
                7,
                B256::ZERO,
                std::iter::empty::<(U256, U256)>(),
            );
        };

        // First boot: fresh start, seed genesis, flush a version-0 snapshot.
        let root_after_seed = {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            assert!(!twig.restored_from_disk(), "a fresh start is not restored");
            assert!(twig.version() == 0 && !twig.restored_from_disk());
            seed(&mut twig);
            twig.flush().unwrap();
            assert_eq!(
                twig.version(),
                0,
                "genesis seeding does not bump the version"
            );
            twig.root_hash()
        };

        // Restart before the first block: the version-0 snapshot is restored.
        {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            assert!(
                twig.restored_from_disk(),
                "a persisted snapshot marks the tree restored"
            );
            assert!(
                twig.version() != 0 || twig.restored_from_disk(),
                "the reseed guard must be false for a restored tree"
            );
            assert_eq!(
                twig.root_hash(),
                root_after_seed,
                "the root must be identical after a guarded restart"
            );
        }

        // Sanity / bug demonstration: reseeding a restored append-slot tree DOES
        // change the root — exactly what the guard prevents.
        {
            let mut twig = PersistentTwig::open(&path, u64::MAX).unwrap();
            seed(&mut twig);
            assert_ne!(
                twig.root_hash(),
                root_after_seed,
                "reseeding a restored append-slot tree changes the root (the F6 bug)"
            );
        }
    }

    #[test]
    fn a_checkpoint_makes_its_folder_and_a_corrupt_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/folder/twig.snapshot");
        save_twig_snapshot(&path, &TwigState::new().snapshot()).unwrap();
        assert!(load_twig_snapshot(&path).unwrap().is_some());
        std::fs::write(&path, b"no snapshot").unwrap();
        assert!(PersistentTwig::open(&path, 10).is_err());
    }

    #[test]
    fn open_empty_when_no_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.snapshot");
        let mut twig = PersistentTwig::open(&path, 10).unwrap();
        assert_eq!(twig.version(), 0);
        assert_eq!(twig.last_snapshot_version(), 0);
        assert_eq!(twig.root_hash(), TwigState::new().root());
    }
}
