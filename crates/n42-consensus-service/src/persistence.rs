use crate::wait_record::{
    SignerState, WAIT_BYTES, WaitRecord, load_signer_state, load_wait,
    store_signer_state,
};
use alloy_primitives::B256;
use n42_chainspec::ValidatorInfo;
use n42_consensus::error::{ConsensusError, ConsensusResult};
use n42_consensus::vote_log::map_io_err;
use n42_consensus::{FLOOR_HELP, NEW_DIRECTORY_HELP, START_OVER_HELP};
use n42_consensus::{ValidatorSet, VoteLogWriter};
use n42_primitives::consensus::QuorumCertificate;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const EXECUTION_LINEAGE_MAGIC: &[u8; 4] = b"N42E";
const EXECUTION_LINEAGE_RECORD_LEN: usize = 4 + 8 + 32 + 16;
const MAX_DURABLE_VOTE_WATERMARK_AHEAD: u64 = 128;
const DURABLE_LOCK_MAGIC: &[u8; 4] = b"N42L";

fn execution_lineage_path(snapshot_path: &Path) -> PathBuf {
    let mut path = snapshot_path.as_os_str().to_os_string();
    path.push(".execution-lineage");
    PathBuf::from(path)
}

/// Appends and fsyncs an exact execution-valid `(view, hash)` proof.
///
/// This log is deliberately separate from the replace-in-place consensus JSON:
/// after FCU returns Valid, Reth and the snapshot can become durable at
/// different instants. Retaining every recent proof lets restart map a Reth
/// head that fell back to any previously validated ancestor without guessing.
pub fn append_execution_lineage_proof(
    snapshot_path: &Path,
    view: u64,
    hash: B256,
) -> io::Result<()> {
    let path = execution_lineage_path(snapshot_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut record = Vec::with_capacity(EXECUTION_LINEAGE_RECORD_LEN);
    record.extend_from_slice(EXECUTION_LINEAGE_MAGIC);
    record.extend_from_slice(&view.to_le_bytes());
    record.extend_from_slice(hash.as_slice());
    let checksum = blake3::hash(&record);
    record.extend_from_slice(&checksum.as_bytes()[..16]);
    debug_assert_eq!(record.len(), EXECUTION_LINEAGE_RECORD_LEN);

    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let len = file.metadata()?.len();
    let complete_len = len - len % EXECUTION_LINEAGE_RECORD_LEN as u64;
    if complete_len != len {
        // Recovery tolerates a torn final record, but a later append must not
        // turn that tail into the prefix of a corrupt complete record. Use a
        // write handle for portable truncation (append-only handles on Windows
        // cannot set_len). The service serializes lineage writes.
        let repair = OpenOptions::new().write(true).open(&path)?;
        repair.set_len(complete_len)?;
        repair.sync_all()?;
    }
    if complete_len == 0 {
        n42_jmt::snapshot::sync_parent_directory(&path)?;
    }
    file.write_all(&record)?;
    file.sync_data()
}

/// Finds the newest durable proof for `canonical_head_hash`.
///
/// A partial final record is tolerated as a crash tear. Any corruption in a
/// complete record fails closed, because silently skipping it could turn an
/// unproven hash/view pair into an accepted recovery point.
pub fn recover_execution_lineage_proof(
    snapshot_path: &Path,
    canonical_head_hash: B256,
) -> io::Result<Option<(u64, B256)>> {
    let path = execution_lineage_path(snapshot_path);
    let mut bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let complete_len = bytes.len() - (bytes.len() % EXECUTION_LINEAGE_RECORD_LEN);
    bytes.truncate(complete_len);

    let mut recovered = None;
    for record in bytes.as_chunks::<EXECUTION_LINEAGE_RECORD_LEN>().0 {
        let payload = &record[..44];
        if &payload[..4] != EXECUTION_LINEAGE_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid execution-lineage record magic",
            ));
        }
        let expected = blake3::hash(payload);
        if record[44..] != expected.as_bytes()[..16] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "execution-lineage record checksum mismatch",
            ));
        }
        let view = u64::from_le_bytes(
            payload[4..12]
                .try_into()
                .expect("fixed execution-lineage view width"),
        );
        let hash = B256::from_slice(&payload[12..44]);
        if hash == canonical_head_hash {
            recovered = Some((view, hash));
        }
    }
    Ok(recovered)
}

/// Snapshot of consensus state persisted to disk.
///
/// Contains the minimum state needed to safely resume after a crash:
/// - `current_view`: prevents restarting from view 1
/// - `locked_qc`: preserves the locking constraint (safety rule)
/// - `last_committed_qc`: tracks the latest committed block
/// - `consecutive_timeouts`: maintains pacemaker backoff state
/// - `scheduled_epoch_transition`: preserves staged epoch changes across restarts
/// - `current_epoch_validators`: the active validator set for the current epoch,
///   so dynamic `proposeAddValidator` changes survive restart without requiring a
///   static `epoch_schedule.json` update
///
/// v4 adds `execution_validated_head_{view,hash}` so the execution-validity
/// guard survives a restart. Without them the guard resets to view 0 while
/// reth's canonical head and the consensus view stream stay persistent — a
/// sync-imported old block could then regress `head_block_hash` and the
/// post-restart catch-up floor would be 0 (see the PR #21 restart-boundary
/// re-audit, findings F1/F2).
///
/// v5 adds `last_commit_voted_view`. Together with the expanded 16-byte vote
/// log, it extends the crash-safe same-view voting guard from R1 to R2.
pub(crate) const SNAPSHOT_VERSION: u32 = 5;

fn default_version() -> u32 {
    SNAPSHOT_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusSnapshot {
    /// Format version for forward compatibility. Defaults to 1 for legacy snapshots.
    #[serde(default = "default_version")]
    pub version: u32,
    pub current_view: u64,
    pub locked_qc: QuorumCertificate,
    pub last_committed_qc: QuorumCertificate,
    /// Pacemaker back-off count `c` at the persisted view; restored (capped
    /// at 128) to size the first view timer after a restart. Liveness only:
    /// no safety rule reads it. A snapshot without the field reads as 0.
    #[serde(default)]
    pub consecutive_timeouts: u32,
    /// The view of the last timer expiry `consecutive_timeouts` includes (0:
    /// none known, and for snapshots written before the field). A
    /// timeout-count journal record ([`load_timeout_count`]) for a higher
    /// view is newer than this snapshot's count and wins at restart.
    #[serde(default)]
    pub timeout_count_view: u64,
    /// Staged epoch transition; persisted so a crash before `advance_epoch()` doesn't lose it.
    #[serde(default)]
    pub scheduled_epoch_transition: Option<(u64, Vec<ValidatorInfo>, u32)>,
    /// Legacy field kept for snapshot-format compatibility.
    /// Authorization is a live session property and is no longer restored across restart.
    #[serde(default, with = "authorized_verifiers_hex")]
    pub authorized_verifiers: Vec<[u8; 48]>,
    /// Number of blocks committed since genesis. Persisted so that the
    /// `MobileRewardManager` does not recompute epoch boundaries from 0
    /// on restart, which could cause duplicate reward payouts.
    #[serde(default)]
    pub committed_block_count: u64,
    /// Last view in which this node cast a Round-1 vote.
    /// Persisted to prevent double-voting after crash recovery (BFT safety).
    #[serde(default)]
    pub last_voted_view: u64,
    /// Last view in which this node cast an R2 CommitVote. Persisted
    /// independently from R1 so crash recovery cannot double-sign either phase.
    #[serde(default)]
    pub last_commit_voted_view: u64,
    /// Active validator set for the current epoch at the time of the snapshot.
    ///
    /// Stored as `(epoch_number, validators, fault_tolerance)`.  On restart this
    /// is used to seed the EpochManager with the correct validator set even when
    /// the static `epoch_schedule.json` has not been updated (e.g. after a
    /// `proposeAddValidator` that crossed an epoch boundary).  The field is
    /// `None` for snapshots written before this field was introduced (v2 →
    /// treated as epoch 0 with the genesis validator set).
    #[serde(default)]
    pub current_epoch_validators: Option<(u64, Vec<ValidatorInfo>, u32)>,
    /// Highest committed view whose block reth confirmed executable at snapshot
    /// time. Restored into `execution_validated_head_view` so the
    /// stale/same-view guards and the catch-up floor keep a persistent
    /// reference clock across restart. `0` for pre-v4 snapshots (missing field).
    #[serde(default)]
    pub execution_validated_head_view: u64,
    /// Block hash paired with `execution_validated_head_view` — the
    /// execution-validated head reth held at snapshot time. Restored into
    /// `head_block_hash` when it matches reth's canonical head on boot.
    /// `B256::ZERO` for pre-v4 snapshots.
    #[serde(default)]
    pub execution_validated_head_hash: B256,
}

/// Selects a restart-safe view for reth's canonical head.
///
/// A view and hash must describe the same block. Restoring a stale view next
/// to reth's newer canonical hash re-opens the backward-FCU window this state
/// is meant to close. Prefer the exact v4 pair, then independently persisted
/// consensus evidence, and finally the last committed QC when both its hash
/// and block count identify reth's tip. If none of those prove the mapping,
/// fail closed instead of guessing a lower view.
pub fn recover_execution_validated_head_view(
    snapshot: &ConsensusSnapshot,
    canonical_head_hash: B256,
    canonical_head_number: u64,
    evidence_head: Option<(u64, B256)>,
) -> Result<(u64, &'static str), String> {
    if canonical_head_number == 0 {
        return Ok((0, "genesis"));
    }

    if snapshot.execution_validated_head_hash != B256::ZERO
        && snapshot.execution_validated_head_hash == canonical_head_hash
    {
        return Ok((snapshot.execution_validated_head_view, "snapshot-exact"));
    }

    if let Some((view, hash)) = evidence_head
        && hash == canonical_head_hash
    {
        return Ok((view, "evidence-exact"));
    }

    if snapshot.committed_block_count == canonical_head_number
        && snapshot.last_committed_qc.block_hash == canonical_head_hash
    {
        return Ok((snapshot.last_committed_qc.view, "commit-qc-exact"));
    }

    Err(format!(
        "cannot map canonical head {canonical_head_hash} at block {canonical_head_number} to a consensus view (snapshot validated view={}, hash={}, committed count={}, last committed view={}, hash={})",
        snapshot.execution_validated_head_view,
        snapshot.execution_validated_head_hash,
        snapshot.committed_block_count,
        snapshot.last_committed_qc.view,
        snapshot.last_committed_qc.block_hash,
    ))
}

/// Serde helper: serialize/deserialize `Vec<[u8; 48]>` as hex strings for human-readable JSON.
mod authorized_verifiers_hex {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(keys: &[[u8; 48]], s: S) -> Result<S::Ok, S::Error> {
        let hex_keys: Vec<String> = keys.iter().map(hex::encode).collect();
        hex_keys.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[u8; 48]>, D::Error> {
        let hex_keys: Vec<String> = Vec::deserialize(d)?;
        hex_keys
            .iter()
            .map(|s| {
                let bytes = hex::decode(s).map_err(serde::de::Error::custom)?;
                let arr: [u8; 48] = bytes
                    .try_into()
                    .map_err(|_| serde::de::Error::custom("expected 48-byte BLS pubkey"))?;
                Ok(arr)
            })
            .collect()
    }
}

/// AM5: a Profile-1 chain runs its genesis validator set in every epoch, so
/// a consensus snapshot of such a chain may not name another set. Checks a
/// loaded snapshot against the genesis set (`genesis`, in index order, and
/// its fault tolerance) before anything is restored from it:
///
/// - `scheduled_epoch_transition` must be absent. Nothing stages a set on
///   Profile 1, so a healthy node always writes `null`.
/// - `current_epoch_validators`, when present with a non-empty list (a node
///   with epochs enabled writes it on every save; with `epochLength` 0 it
///   is `null`), must be the genesis set: the same number of validators,
///   and at every index the same BLS public key (48 bytes) and the same
///   address, with the same fault tolerance. That is what the writer
///   stores (`ValidatorSet::validator_infos` of a set built from the
///   genesis or from an earlier snapshot of it).
///
/// Not compared: the epoch number stored with the set (older snapshots
/// kept it at 0 across boundaries) and `p2p_peer_id` (a transport binding,
/// not part of the committee).
pub fn profile1_snapshot_names_genesis_set(
    genesis: &[ValidatorInfo],
    genesis_fault_tolerance: u32,
    snapshot: &ConsensusSnapshot,
) -> Result<(), String> {
    if let Some((epoch, validators, _)) = &snapshot.scheduled_epoch_transition {
        return Err(format!(
            "scheduled_epoch_transition stages {} validators for epoch {epoch}",
            validators.len()
        ));
    }
    let Some((_, validators, fault_tolerance)) = &snapshot.current_epoch_validators else {
        return Ok(());
    };
    if validators.is_empty() {
        // The reader ignores an empty list and uses the genesis set.
        return Ok(());
    }
    if validators.len() != genesis.len() {
        return Err(format!(
            "current_epoch_validators has {} validators, the genesis set has {}",
            validators.len(),
            genesis.len()
        ));
    }
    for (index, (snap, own)) in validators.iter().zip(genesis).enumerate() {
        if snap.bls_public_key.to_bytes() != own.bls_public_key.to_bytes() {
            return Err(format!(
                "current_epoch_validators has another BLS public key at index {index}"
            ));
        }
        if snap.address != own.address {
            return Err(format!(
                "current_epoch_validators has address {} at index {index}, the genesis set has {}",
                snap.address, own.address
            ));
        }
    }
    if *fault_tolerance != genesis_fault_tolerance {
        return Err(format!(
            "current_epoch_validators has fault tolerance {fault_tolerance}, the genesis set has {genesis_fault_tolerance}"
        ));
    }
    Ok(())
}

impl ConsensusSnapshot {
    /// Validates internal consistency: `last_committed ≤ locked ≤ current_view`.
    pub fn validate(&self) -> Result<(), String> {
        if self.locked_qc.view > self.current_view {
            return Err(format!(
                "locked_qc.view ({}) > current_view ({})",
                self.locked_qc.view, self.current_view
            ));
        }
        if self.last_committed_qc.view > self.locked_qc.view {
            return Err(format!(
                "last_committed_qc.view ({}) > locked_qc.view ({})",
                self.last_committed_qc.view, self.locked_qc.view
            ));
        }
        let maximum_vote_watermark = self
            .current_view
            .saturating_add(MAX_DURABLE_VOTE_WATERMARK_AHEAD);
        if self.last_voted_view > maximum_vote_watermark {
            return Err(format!(
                "last_voted_view ({}) exceeds bounded recovery watermark {} for current_view ({})",
                self.last_voted_view, maximum_vote_watermark, self.current_view
            ));
        }
        if self.last_commit_voted_view > maximum_vote_watermark {
            return Err(format!(
                "last_commit_voted_view ({}) exceeds bounded recovery watermark {} for current_view ({})",
                self.last_commit_voted_view, maximum_vote_watermark, self.current_view
            ));
        }
        if let Some((target_epoch, validators, fault_tolerance)) = &self.scheduled_epoch_transition
        {
            if *target_epoch == 0 {
                return Err("scheduled_epoch_transition target epoch must be > 0".to_string());
            }
            if validators.is_empty() {
                return Err("scheduled_epoch_transition has empty validator set".to_string());
            }
            ValidatorSet::validate_params(validators.len(), *fault_tolerance)
                .map_err(|e| format!("scheduled_epoch_transition invalid: {e}"))?;
            let peer_id_presence = validators
                .iter()
                .filter(|validator| validator.p2p_peer_id.is_some())
                .count();
            if peer_id_presence != 0 && peer_id_presence != validators.len() {
                return Err(
                    "scheduled_epoch_transition must either define p2p_peer_id for all validators or omit it for all"
                        .to_string(),
                );
            }
            let mut seen_peer_ids = std::collections::HashSet::new();
            for validator in validators {
                if let Some(peer_id) = validator.parsed_p2p_peer_id().map_err(|error| {
                    format!("scheduled_epoch_transition has invalid p2p_peer_id: {error}")
                })? && !seen_peer_ids.insert(peer_id)
                {
                    return Err(format!(
                        "scheduled_epoch_transition has duplicate validator p2p_peer_id: {peer_id}"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Atomically saves the consensus snapshot to a JSON file.
///
/// Uses temp-file + rename to prevent corruption from partial writes.
/// On POSIX systems, `rename` is atomic within the same filesystem.
pub fn save_consensus_state(path: &Path, snapshot: &ConsensusSnapshot) -> io::Result<()> {
    // Validate snapshot before persisting to avoid writing corrupted state.
    // AM48 1.5b (the SAVE guard): a hit keeps refusing to write (the file on
    // disk, and its lock, stay as they were), logs at ERROR, counts and
    // debug-asserts; it never panics in release. The restart repair (1.5b)
    // covers a lock written above the snapshot's view.
    snapshot.validate().map_err(|e| {
        tracing::error!(target: "n42::cl::sync", path = %path.display(), view = snapshot.current_view,
            lock_view = snapshot.locked_qc.view, committed_view = snapshot.last_committed_qc.view,
            reason = %e, "AM48 1.5b SAVE guard: refusing to persist an invalid consensus snapshot");
        metrics::counter!("n42_am48_snapshot_save_refused_total").increment(1);
        // The debug_assert covers the AM48 1.5b invariant (lock not above
        // the view), which no honest path breaks. A committed QC above the
        // durable lock has an honest trigger (#170 delta review item 6): a
        // failed `record_lock` in `advance_durable_lock_on_commit` keeps the
        // durable lock below the commit (it warns and the commit stands), so
        // that refusal logs and counts only.
        debug_assert!(
            snapshot.locked_qc.view <= snapshot.current_view,
            "AM48 1.5b SAVE guard: invalid consensus snapshot: {e}"
        );
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("refusing to persist invalid snapshot: {e}"),
        )
    })?;

    let json = serde_json::to_string_pretty(snapshot)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(json.as_bytes())?;
        // fsync ensures data hits disk before rename; without it a crash after
        // rename could leave a zero-length file (data still in page cache).
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    n42_jmt::snapshot::sync_parent_directory(path)
}

/// Loads a consensus snapshot from a JSON file.
///
/// Returns `Ok(None)` if the file does not exist (fresh start).
/// Returns `Err` if the file exists but cannot be parsed or fails validation.
pub fn load_consensus_state(path: &Path) -> io::Result<Option<ConsensusSnapshot>> {
    match std::fs::read_to_string(path) {
        Ok(json) => {
            // v2 changed BitVec serde from per-bool to packed_bits.
            // Old snapshots cannot be deserialized into the new format,
            // so we probe the version field first before full deserialization.
            let probe: serde_json::Value = serde_json::from_str(&json)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let probed_version = probe.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
            if probed_version < 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "consensus snapshot v{probed_version} predates packed_bits format v2; refusing unsafe fresh start"
                    ),
                ));
            }
            let has_r2_vote_view = probe.get("last_commit_voted_view").is_some();

            let mut snapshot: ConsensusSnapshot = serde_json::from_str(&json)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            if snapshot.version < 5 {
                // Pre-v5 snapshots did not distinguish R1 from R2. Assuming
                // the R1 view was also R2-voted can cost liveness for one view,
                // but guessing zero could let a restarted validator double-sign.
                snapshot.last_commit_voted_view = snapshot
                    .last_commit_voted_view
                    .max(snapshot.last_voted_view);
            } else if !has_r2_vote_view {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "consensus snapshot v5+ is missing last_commit_voted_view",
                ));
            }

            if snapshot.version > SNAPSHOT_VERSION {
                tracing::warn!(
                    snapshot_version = snapshot.version,
                    supported_version = SNAPSHOT_VERSION,
                    "consensus snapshot has newer version than supported; \
                     loading anyway but some fields may be ignored"
                );
            }

            if let Err(reason) = snapshot.validate() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("consensus snapshot failed validation: {reason}"),
                ));
            }

            Ok(Some(snapshot))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// ── Vote log: durable last-voted-view storage ───────────────────────────────
//
// Fixed-size file of u64 LE records: highest R1 vote view at offset 0,
// highest R2 CommitVote view at offset 8, (E7a) highest view a Timeout was
// sent in at offset 16, and (AM43) the vote floor at offset 24
// (`VOTE_FLOOR_UNKNOWN` when it started without a floor source). Each field is overwritten in
// place + fsync'd before its signature is produced. Older 8-, 16- and 24-byte
// files still load; missing fields read as 0 ("no timeout", "no floor").

const VOTE_LOG_FIELD_BYTES: u64 = 8;
const VOTE_LOG_V2_BYTES: u64 = 16;
const VOTE_LOG_V3_BYTES: u64 = 24;
const VOTE_LOG_TIMEOUT_OFFSET: u64 = 16;
const VOTE_LOG_FLOOR_OFFSET: u64 = 24;
const VOTE_LOG_BYTES: u64 = 32;

/// Every watermark the vote log holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoteLogRecord {
    /// Highest view a Round-1 vote was signed in.
    pub last_voted_view: u64,
    /// Highest view a CommitVote was signed in.
    pub last_commit_voted_view: u64,
    /// Highest view a Timeout was signed in (E7a); 0 for files written
    /// before the field existed.
    pub last_timeout_view: u64,
    /// AM43 vote floor; [`n42_consensus::VOTE_FLOOR_UNKNOWN`] when the node
    /// started without its journal and without a floor source (it abstains),
    /// 0 for files written before the field existed.
    pub vote_floor: u64,
}

impl VoteLogRecord {
    /// No vote, timeout or floor recorded: the all-zero file this client
    /// creates on a fresh start (AM43 rule 5 counts it as "no journal").
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

fn invalid_vote_log_length(len: u64) -> String {
    let help = if len > VOTE_LOG_BYTES && len < VOTE_LOG_OPEN_BYTES {
        format!(". The marker in it is cut off. {}", torn_mark_help())
    } else {
        String::new()
    };
    format!("invalid vote log length {len}; expected 8, 16, 24, 32, 40 or {WAIT_BYTES} bytes{help}")
}

/// Reads every persisted watermark. A missing file means no votes and no
/// timeout. The legacy 8-byte R1-only format conservatively treats the same
/// view as already R2-voted; this may suppress one vote after upgrade but
/// cannot enable a double signature. Fields a shorter file lacks load as 0.
pub fn load_vote_log(path: &Path) -> io::Result<VoteLogRecord> {
    if let Some(wait) = load_wait(path)? {
        return Ok(VoteLogRecord {
            last_voted_view: wait.last_voted_view,
            last_commit_voted_view: wait.last_commit_voted_view,
            last_timeout_view: wait.last_timeout_view,
            vote_floor: n42_consensus::VOTE_FLOOR_UNKNOWN,
        });
    }
    match std::fs::File::open(path) {
        Ok(mut f) => {
            let len = f.metadata()?.len();
            if ![
                VOTE_LOG_FIELD_BYTES,
                VOTE_LOG_V2_BYTES,
                VOTE_LOG_V3_BYTES,
                VOTE_LOG_BYTES,
                VOTE_LOG_OPEN_BYTES,
            ]
            .contains(&len)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    invalid_vote_log_length(len),
                ));
            }
            let mut fields = [0u64; 4];
            for field in fields
                .iter_mut()
                .take((len / VOTE_LOG_FIELD_BYTES) as usize)
            {
                let mut bytes = [0u8; 8];
                f.read_exact(&mut bytes)?;
                *field = u64::from_le_bytes(bytes);
            }
            if len == VOTE_LOG_OPEN_BYTES {
                let mut mark = [0u8; 8];
                f.read_exact(&mut mark)?;
                check_vote_log_mark(path, &mark)?;
            }
            if len == VOTE_LOG_FIELD_BYTES {
                fields[1] = fields[0];
            }
            Ok(VoteLogRecord {
                last_voted_view: fields[0],
                last_commit_voted_view: fields[1],
                last_timeout_view: fields[2],
                vote_floor: fields[3],
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(VoteLogRecord::default()),
        Err(e) => Err(e),
    }
}

impl JournalState {
    /// Whether no start with this journal abstains: it holds what the key signed
    /// or a floor ([`check_stored_views`], [`plan_vote_floor`]).
    pub fn rules_out_abstention(&self) -> bool {
        matches!(self, Self::Present(record)
            if !record.is_empty() && record.vote_floor != n42_consensus::VOTE_FLOOR_UNKNOWN)
    }
}

/// [`load_vote_log`], where an empty file records nothing, like an absent one: a
/// stop between creating the log and filling it leaves one.
pub(crate) fn load_vote_log_or_empty(path: &Path) -> io::Result<VoteLogRecord> {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0) {
        return Ok(VoteLogRecord::default());
    }
    load_vote_log(path)
}

/// AM43: what the consensus journal holds at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalState {
    /// No journal: the vote log is absent, empty, or all zero as this client
    /// creates it, and no durable lock exists. The operator floor applies, or
    /// the node abstains (AM43 interim rule).
    Missing,
    /// A readable journal with these watermarks. They are all zero only where
    /// the log carries the new-key marker ([`record_new_key`]): this key signed
    /// nothing yet.
    Present(VoteLogRecord),
}

/// What to do about a durable lock without its vote record (devlog-294).
fn partial_journal_help() -> String {
    format!(
        "Do not delete or move locked_qc.bin: that throws the lock away. Never put a copy of vote_log.bin or of this directory back: a copy does not hold what the key signed after it. {NEW_DIRECTORY_HELP}"
    )
}

/// In a consensus directory whose key signs elsewhere now.
pub const RETIRED_FILE: &str = "handed_over";

/// Refuses directories that are marked as retired ([`RETIRED_FILE`], whatever it is or
/// holds): their key may have signed elsewhere since. Reads only; call before anything
/// in them is written, on every way to start.
pub fn refuse_retired(dirs: &[&Path]) -> io::Result<()> {
    for dir in dirs {
        // Anything but "not there" counts as there.
        match dir.join(RETIRED_FILE).symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is retired ({RETIRED_FILE}): its key signs from another directory, and no node starts here again. Leave the file where it is",
                        dir.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// In a node's datadir: `n42` or `ethereum`, the mode its database was made in.
pub const CHAIN_MODE_FILE: &str = "n42_chain_mode";

/// Refuses the datadir of the other mode: an N42 mark in the genesis changes
/// the rules but not always the genesis hash, which is all reth compares. A
/// datadir without the file gets it. Call before the database is opened.
pub fn check_chain_mode(datadir: &Path, native: bool) -> io::Result<()> {
    let mode = if native { "n42" } else { "ethereum" };
    let path = datadir.join(CHAIN_MODE_FILE);
    match std::fs::read_to_string(&path) {
        Ok(stored) if stored == mode => Ok(()),
        Ok(stored) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} holds a database made in mode {stored:?} ({CHAIN_MODE_FILE}), and this genesis means mode {mode:?}",
                datadir.display()
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(datadir)?;
            let written = path.with_extension("tmp");
            std::fs::write(&written, mode)?;
            std::fs::rename(written, path)
        }
        Err(error) => Err(error),
    }
}

/// Profile-1 nodes have written 32 bytes since 81e5dfaf (pin 675a9448 has it), so a
/// log of 8, 16 or 24 bytes is taken for a file that was cut off, not for an older
/// format. Only development builds before that wrote less.
/// [`load_vote_log`] would read the fields after the cut as 0 (the views given
/// up, the vote floor) and the key could sign there again. Refused; an empty
/// file is not: [`classify_journal`] takes it for a lost log.
///
/// Call before the vote log is opened (opening extends it to 32 bytes).
pub fn refuse_cut_vote_log(vote_log_path: &Path) -> io::Result<()> {
    let len = match std::fs::metadata(vote_log_path) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if len == 0 || len >= VOTE_LOG_BYTES {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the vote log {} is cut off: {len} bytes, and this node writes {VOTE_LOG_BYTES}. What the missing part said is unknown. Never put a copy of vote_log.bin or of this directory back: a copy does not hold what the key signed after it. {NEW_DIRECTORY_HELP}",
            vote_log_path.display()
        ),
    ))
}

/// AM43 rule 5: classifies the journal beside `vote_log_path` before the
/// vote log is opened (opening creates it). An unreadable or wrongly sized
/// vote log, a damaged durable lock, a damaged journal-open marker, or a
/// durable lock without any vote record is refused rather than treated as
/// missing, unless the vote log's journal-open marker ([`record_journal_open`])
/// shows that this data directory started without a journal and without a floor
/// (plan `None`): such a node writes `locked_qc.bin` before its first R2
/// record (AM35) and on a commit it never voted on (AM35
/// `advance_durable_lock_on_commit`), with the vote log still all zero. That
/// start classifies as missing again, as its first start did, and keeps the
/// durable lock (`restart_lock` takes the higher copy).
///
/// An all-zero log with the new-key marker ([`record_new_key`]) is a record: the
/// operator said that this key starts new, and every signature since then would
/// be in this log.
pub fn classify_journal(vote_log_path: &Path) -> io::Result<JournalState> {
    let record = load_vote_log_or_empty(vote_log_path)?;
    let lock = load_durable_lock(vote_log_path)?;
    if !record.is_empty() || load_new_key(vote_log_path)? {
        return Ok(JournalState::Present(record));
    }
    if lock.is_some() && !load_journal_open(vote_log_path)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "durable lock {} exists but the vote log {} records nothing and carries no journal-open marker; the consensus journal is partial (AM43). {}",
                durable_lock_path(vote_log_path).display(),
                vote_log_path.display(),
                partial_journal_help()
            ),
        ));
    }
    Ok(JournalState::Missing)
}

/// The journal of a start, and the view of a durable lock that lies there alone: its
/// vote record is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalAtStart {
    /// What the journal holds.
    pub state: JournalState,
    /// The view of a lock without its vote record.
    pub lock_alone: Option<u64>,
}

/// [`classify_journal`] for a start. A durable lock beside a lost vote log shows that
/// the key took part, not what it signed. A validator that `may_wait` (Profile 1, other
/// members in its set) then has no journal: it keeps the lock and signs nothing until
/// its wait ends. Any other node, and a floor from the operator, is refused.
///
/// Lost: absent, of 0 bytes, or all zero without a marker or with the one of a start that
/// found no log. A log or a lock that is damaged is refused as before.
///
/// A floor that nothing explains is lost too, for a validator that `may_wait`
/// ([`unexplained_floor`]): no later floor lies below it.
///
/// Call before anything is written.
pub fn classify_journal_at_start(
    vote_log_path: &Path,
    operator_floor: Option<u64>,
    may_wait: bool,
) -> io::Result<JournalAtStart> {
    if may_wait && let Some(floor) = unexplained_floor(vote_log_path)? {
        tracing::warn!(
            target: "n42::cl::persistence",
            floor,
            vote_log = %vote_log_path.display(),
            "the vote log holds a floor and no signature, and nothing says how the floor came here: it counts as no vote record, and no later floor lies below it"
        );
        return Ok(JournalAtStart {
            state: JournalState::Missing,
            lock_alone: None,
        });
    }
    let lock = match load_durable_lock(vote_log_path)? {
        Some(lock) if may_wait && holds_no_record(vote_log_path)? => lock,
        _ => {
            return Ok(JournalAtStart {
                state: classify_journal(vote_log_path)?,
                lock_alone: None,
            });
        }
    };
    if let Some(floor) = operator_floor {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "vote floor {floor} was given, but the vote log {} is lost (missing, empty or all zero) beside the durable lock of view {}: what this key signed is unknown, and the floor cannot be checked against it. No floor is accepted in this data directory. Start here WITHOUT a floor: the node keeps the lock and signs nothing until its wait ends. If {} is there, move it away first: a start without that floor is refused while the file is there. {}",
                vote_log_path.display(),
                lock.view,
                vote_floor_request_path(vote_log_path).display(),
                partial_journal_help()
            ),
        ));
    }
    tracing::warn!(
        target: "n42::cl::persistence",
        lock_view = lock.view,
        lock_block = %lock.block_hash,
        vote_log = %vote_log_path.display(),
        "the vote record is missing beside the durable lock: what this key signed is unknown. The node keeps the lock and signs nothing until its wait ends"
    );
    Ok(JournalAtStart {
        state: JournalState::Missing,
        lock_alone: Some(lock.view),
    })
}

/// The floor of a vote log that shows no signature of this key, a Timeout included, when
/// nothing explains the floor: neither the marker of a key that starts new, nor the record
/// of the wait that ended with this floor and a lock that is still here.
fn unexplained_floor(vote_log_path: &Path) -> io::Result<Option<u64>> {
    let record = load_vote_log_or_empty(vote_log_path)?;
    let signed = record
        .last_voted_view
        .max(record.last_commit_voted_view)
        .max(record.last_timeout_view);
    if signed > 0
        || record.vote_floor == 0
        || record.vote_floor == n42_consensus::VOTE_FLOOR_UNKNOWN
        || load_new_key(vote_log_path)?
    {
        return Ok(None);
    }
    let lock = load_durable_lock(vote_log_path)?;
    let explained = load_signer_state(vote_log_path)?
        .zip(lock)
        .is_some_and(|(state, lock)| {
            state.floor == record.vote_floor
                && (lock.view > state.lock_view
                    || (lock.view == state.lock_view && lock.block_hash == state.lock_hash))
        });
    Ok((!explained).then_some(record.vote_floor))
}

/// A start with a lock alone ([`JournalAtStart::lock_alone`]) signs nothing: any other
/// plan than to wait ends it.
pub fn refuse_signing_with_a_lock_alone(
    lock_alone: Option<u64>,
    plan: VoteFloorPlan,
) -> io::Result<()> {
    match lock_alone {
        Some(view) if plan != VoteFloorPlan::Abstain => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the vote record is missing beside the durable lock of view {view}, and this start would sign ({plan:?}). {}",
                partial_journal_help()
            ),
        )),
        _ => Ok(()),
    }
}

// ── Journal-open marker: a start without a journal and without a floor ──────
//
// A fifth vote-log field, written once before consensus starts on a start
// whose journal is missing and whose plan is `VoteFloorPlan::None`: the
// 32-byte all-zero log grows to 40 bytes, bytes 32..40 = "N42OPEN1" (the
// file is then fsync'd and its directory synced). Inside the vote log, it is
// lost with the log: a lost or deleted log reads as absent with no marker, and
// a lock beside it is still refused. It carries no view and no floor:
// `load_vote_log` reads the four fields as before (the floor field, `Floor` or
// the `VOTE_FLOOR_UNKNOWN` abstain sentinel, is unaffected) and no vote
// decision changes; `FileVoteLog` writes only offsets 0..32 and keeps the
// length. Pin 675a9448 refuses a 40-byte vote log cleanly ("invalid vote log
// length 40"), so a member started this way does not run on that binary.

const VOTE_LOG_OPEN_BYTES: u64 = 40;
const JOURNAL_OPEN_MARK: &[u8; 8] = b"N42OPEN1";

// The new-key marker (devlog-294), the other value of the same field: the
// operator started this key with floor 0 ("no key of this chain ever signed").
// Without it a restart before the first signature finds an all-zero log, which
// is no record, and abstains; a chain restarted as a whole then waits forever.
// As it is inside the log, it is lost with it. It is kept when a floor is written;
// the first signature and an abstention end it ([`FileVoteLog`]).
const NEW_KEY_MARK: &[u8; 8] = b"N42NEWK1";

// The started markers, further values of the same field. Every start that may sign
// writes one before anything else in the journal ([`record_started`]). There is no
// way back for the directory. They say nothing about votes. The two older markers
// have a started form each with the same meaning.
const STARTED_MARK: &[u8; 8] = b"N42STRT1";
/// The start found no vote log, or one that records nothing and has no marker. While it
/// is all zero it is a lost one beside a snapshot ([`refuse_floor_for_lost_vote_log`]).
/// Ends with the first record, a floor of 0 included.
const STARTED_NO_LOG_MARK: &[u8; 8] = b"N42STRL1";
const STARTED_JOURNAL_OPEN_MARK: &[u8; 8] = b"N42STRO1";
const STARTED_NEW_KEY_MARK: &[u8; 8] = b"N42STRN1";
const STARTED_MARKS: [&[u8; 8]; 4] = [
    STARTED_MARK,
    STARTED_NO_LOG_MARK,
    STARTED_JOURNAL_OPEN_MARK,
    STARTED_NEW_KEY_MARK,
];

/// What to do about a marker that is cut off or damaged. A log with the journal-open
/// marker keeps its length when votes are recorded, so its votes may be real.
fn torn_mark_help() -> String {
    format!(
        "If this was the very first start of a new chain and no key ever signed anything on this genesis, Timeouts included (then there is neither a locked_qc.bin nor a consensus_state.json here), remove the vote log and start with the same floor again. Otherwise the vote record is lost. On Profile 1 with more than one validator, and only if there is no locked_qc.bin here: move the vote log away and start without a floor; the node abstains and collects one from the other members. In every other case: {}",
        partial_journal_help()
    )
}

fn check_vote_log_mark(path: &Path, mark: &[u8; 8]) -> io::Result<()> {
    if mark == JOURNAL_OPEN_MARK || mark == NEW_KEY_MARK || STARTED_MARKS.contains(&mark) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "vote log {} has a damaged or unknown marker; refusing to guess (AM43). {}",
            path.display(),
            torn_mark_help()
        ),
    ))
}

/// The marker of a vote log. An absent or 8- to 32-byte log has none; a
/// 40-byte log whose last 8 bytes are no marker is an error (refused, never
/// guessed).
fn load_vote_log_mark(vote_log_path: &Path) -> io::Result<Option<[u8; 8]>> {
    let bytes = match std::fs::read(vote_log_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if bytes.len() as u64 != VOTE_LOG_OPEN_BYTES {
        return Ok(None);
    }
    let mut mark = [0u8; 8];
    mark.copy_from_slice(&bytes[VOTE_LOG_BYTES as usize..]);
    check_vote_log_mark(vote_log_path, &mark)?;
    Ok(Some(mark))
}

/// Whether the vote log carries the journal-open marker.
pub fn load_journal_open(vote_log_path: &Path) -> io::Result<bool> {
    Ok(load_vote_log_mark(vote_log_path)?
        .is_some_and(|mark| [JOURNAL_OPEN_MARK, STARTED_JOURNAL_OPEN_MARK].contains(&&mark)))
}

/// Whether the vote log carries the new-key marker.
pub fn load_new_key(vote_log_path: &Path) -> io::Result<bool> {
    Ok(load_vote_log_mark(vote_log_path)?.is_some_and(|mark| is_new_key(&mark)))
}

fn is_new_key(mark: &[u8; 8]) -> bool {
    mark == NEW_KEY_MARK || mark == STARTED_NEW_KEY_MARK
}

/// Marks the vote log as started, durably. The four fields and what an older marker
/// says are kept; one without a record and without a marker, or an absent one, becomes
/// an all-zero log whose marker says so. Written as a new file, so a crash leaves the
/// old log or the marked one. A symbolic link is refused: the rename would replace the
/// link and leave the log it names as it was.
///
/// Call once the start's checks of the journal have passed, before its first write
/// there. If it fails the start must end.
pub fn record_started(vote_log_path: &Path) -> io::Result<()> {
    record_started_with_io(vote_log_path, &crate::view_entry::OsJournalIo)
}

fn record_started_with_io(
    vote_log_path: &Path,
    io: &dyn crate::view_entry::JournalIo,
) -> io::Result<()> {
    use crate::view_entry::JournalFile;
    if std::fs::symlink_metadata(vote_log_path).is_ok_and(|meta| meta.is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is a symbolic link; the file itself must lie in the consensus directory",
        ));
    }
    let found = load_vote_log_mark(vote_log_path)?;
    let record = load_vote_log_or_empty(vote_log_path)?;
    // The long form says more than any marker.
    let waits = load_wait(vote_log_path)?.is_some();
    let mark = match &found {
        _ if waits => {
            io.sync_data(JournalFile::VoteLog, &File::open(vote_log_path)?)?;
            return io.sync_dir(JournalFile::VoteLog, vote_log_path);
        }
        Some(mark) if STARTED_MARKS.contains(&mark) => {
            // It may be from a start that ended before its last sync.
            io.sync_data(JournalFile::VoteLog, &File::open(vote_log_path)?)?;
            return io.sync_dir(JournalFile::VoteLog, vote_log_path);
        }
        Some(mark) if mark == JOURNAL_OPEN_MARK => STARTED_JOURNAL_OPEN_MARK,
        Some(_) => STARTED_NEW_KEY_MARK,
        None if record.is_empty() => STARTED_NO_LOG_MARK,
        None => STARTED_MARK,
    };
    let mut bytes = Vec::with_capacity(VOTE_LOG_OPEN_BYTES as usize);
    for field in [
        record.last_voted_view,
        record.last_commit_voted_view,
        record.last_timeout_view,
        record.vote_floor,
    ] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    bytes.extend_from_slice(mark);
    if let Some(parent) = vote_log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    replace_vote_log(io, vote_log_path, &bytes)?;
    io.sync_dir(JournalFile::VoteLog, vote_log_path)
}

/// Puts a new file with `bytes` in the place of the vote log and returns its handle:
/// temporary file, fdatasync, rename. The caller syncs the directory. A temporary file
/// that a stop left behind is overwritten and never read.
pub(crate) fn replace_vote_log(
    io: &dyn crate::view_entry::JournalIo,
    path: &Path,
    bytes: &[u8],
) -> io::Result<File> {
    use crate::view_entry::JournalFile;
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    io.write_at(JournalFile::NewVoteLog, &mut file, 0, bytes)?;
    io.sync_data(JournalFile::NewVoteLog, &file)?;
    crate::qualification_abort_at("vote_log_replacement_written");
    io.rename(JournalFile::VoteLog, &tmp, path)?;
    Ok(file)
}

/// Whether nothing says what the log is: absent, or without a record and without a
/// marker, or marked so by a start that found it like that.
pub(crate) fn holds_no_record(vote_log_path: &Path) -> io::Result<bool> {
    let mark = load_vote_log_mark(vote_log_path)?;
    Ok(mark.is_none_or(|mark| &mark == STARTED_NO_LOG_MARK)
        && load_vote_log_or_empty(vote_log_path)?.is_empty())
}

/// [`FileVoteLog::mark_new_key`] on a log that nobody has open: a handle opened
/// before would go on writing the replaced file.
pub fn record_new_key(vote_log_path: &Path) -> io::Result<()> {
    FileVoteLog::open(vote_log_path.to_owned())?.mark_new_key()
}

/// The journal of a Profile-1 start beside its snapshot. A vote is in the vote
/// log before any snapshot can record it, so an all-zero log beside a snapshot
/// with votes is not the log this key signed with, whatever its marker says: no
/// record.
pub fn journal_beside_snapshot(
    journal: JournalState,
    snapshot: Option<&ConsensusSnapshot>,
) -> JournalState {
    let voted = snapshot.is_some_and(|snapshot| {
        snapshot.last_voted_view > 0 || snapshot.last_commit_voted_view > 0
    });
    match journal {
        JournalState::Present(record) if record.is_empty() && voted => JournalState::Missing,
        _ => journal,
    }
}

/// Beside the vote log of a validator that lost its vote record: what an older
/// log, put back later, must not undo.
pub const VOTE_RECORD_LOSS_FILE: &str = "vote_record_loss";
const VOTE_RECORD_LOSS_TAG: &str = "N42 vote record lost v1 ";

/// The content of [`VOTE_RECORD_LOSS_FILE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteRecordLoss {
    /// The node abstains; it knew of this view when it began to.
    Abstaining(u64),
    /// It got this floor afterwards, from the operator or by a commit above the
    /// floor collected from view reports (ruling 52 (h)).
    Floor(u64),
}

fn vote_record_loss_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name(VOTE_RECORD_LOSS_FILE)
}

/// Reads the record of a loss; `None` when this key never lost its log here.
pub fn load_vote_record_loss(vote_log_path: &Path) -> io::Result<Option<VoteRecordLoss>> {
    let path = vote_record_loss_path(vote_log_path);
    let text = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let loss = text
        .strip_prefix(VOTE_RECORD_LOSS_TAG)
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(kind, view)| {
            let view = view.parse().ok()?;
            match kind {
                "abstaining" => Some(VoteRecordLoss::Abstaining(view)),
                "floor" => Some(VoteRecordLoss::Floor(view)),
                _ => None,
            }
        });
    loss.map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is damaged; it says how this key lost its vote record. {NEW_DIRECTORY_HELP}",
                path.display()
            ),
        )
    })
}

/// Writes the record of a loss durably. An abstaining start calls it before it
/// journals the abstention; [`FileVoteLog`] replaces it once a floor is
/// journalled.
pub fn store_vote_record_loss(vote_log_path: &Path, loss: VoteRecordLoss) -> io::Result<()> {
    if load_vote_record_loss(vote_log_path)? == Some(loss) {
        return Ok(());
    }
    let (kind, view) = match loss {
        VoteRecordLoss::Abstaining(view) => ("abstaining", view),
        VoteRecordLoss::Floor(view) => ("floor", view),
    };
    let path = vote_record_loss_path(vote_log_path);
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(format!("{VOTE_RECORD_LOSS_TAG}{kind} {view}\n").as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    n42_jmt::snapshot::sync_parent_directory(&path)
}

/// What the disk says of this key heard elsewhere: the view where the last wait ended, and
/// the count, and whether that wait had a floor from view reports.
fn own_key_record(vote_log_path: &Path) -> io::Result<(u64, u32, bool)> {
    let ended = load_signer_state(vote_log_path)?;
    let waits = load_wait(vote_log_path)?;
    let count = ended
        .map_or(0, |state| state.count)
        .max(waits.map_or(0, |wait| wait.count));
    let (base, collected) = ended.map_or((0, false), |state| (state.base, state.collected));
    Ok((base, count, collected))
}

/// From now on `engine` looks for its own key while it signs, too. For a member of a set
/// with others: nobody else can end the wait that follows.
pub fn watch_own_key(engine: &mut n42_consensus::ConsensusEngine, vote_log_path: &Path) -> io::Result<()> {
    let (base, count, collected) = own_key_record(vote_log_path)?;
    engine.watch_own_key(base, count, collected);
    Ok(())
}

/// The floor of a member that waits with one given by the operator.
pub fn load_given_floor(vote_log_path: &Path) -> io::Result<u64> {
    let given = load_wait(vote_log_path)?.map_or(0, |wait| wait.given);
    match given {
        0 => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the vote log holds no given floor",
        )),
        floor => Ok(floor),
    }
}

/// Starts the abstention of a validator that lost its vote record and has no floor
/// from the operator. `stored` is [`StoredViews::for_reports_floor`],
/// `snapshot_view` the consensus snapshot's view (0: none). Returns the highest view
/// known here, an earlier loss record's included; the engine is told it, so a floor
/// from view reports is never below the record (rule 5e).
///
/// The record beside the log is written first: a vote log from before the loss, put
/// back later, is refused by it ([`refuse_older_vote_log`]).
pub fn begin_abstention(
    engine: &mut n42_consensus::ConsensusEngine,
    vote_log: &dyn VoteLogWriter,
    vote_log_path: &Path,
    stored: u64,
    snapshot_view: u64,
) -> io::Result<u64> {
    let recorded = match load_vote_record_loss(vote_log_path)? {
        Some(VoteRecordLoss::Abstaining(view) | VoteRecordLoss::Floor(view)) => view,
        None => 0,
    };
    // An earlier wait ended with this floor and this lock.
    let ended = load_signer_state(vote_log_path)?.map_or(0, |state| {
        state.floor.max(state.lock_view).max(state.base)
    });
    let known = stored
        .max(ended)
        .max(snapshot_view)
        .max(engine.current_view())
        .max(engine.locked_qc().view)
        .max(recorded);
    // A floor collected before a stop: the next one is not below it.
    let before = load_wait(vote_log_path)?;
    let (least, own_view) = before.map_or((0, 0), |wait| (wait.least, wait.own_view));
    engine.note_stored_view(known.max(least));
    store_vote_record_loss(vote_log_path, VoteRecordLoss::Abstaining(known))?;
    vote_log.begin_wait(known).map_err(io::Error::other)?;
    engine.abstain_without_vote_floor();
    // A message of this key that came back before a stop asks for as much as before.
    if let Some(wait) = before.filter(|wait| wait.given > 0) {
        engine.wait_with_given_floor(
            wait.given,
            wait.barred,
            wait.reason == crate::wait_record::WaitReason::OwnMessage,
        );
        if wait.reason == crate::wait_record::WaitReason::Handed {
            let dir = vote_log_path.parent().unwrap_or(Path::new("."));
            let begun = crate::handover::start::read_begun(dir)?;
            // `check_lock` has asked for the file at this start.
            engine.wait_for_handed_lock(begun.map_or(0, |begun| begun.signed_up_to));
        }
    }
    engine.note_own_signed_view(own_view);
    Ok(known.max(least))
}

/// The abstention of a validator that lost its vote record is a mark in the vote
/// log. A log from before the loss, put back by hand, has no such mark and
/// looks like a full record, but it does not hold what the key signed between
/// the copy and the loss. [`VOTE_RECORD_LOSS_FILE`] keeps the abstention, and
/// later the floor that ended it, in a second place; a log that knows neither
/// is refused, and so is an operator floor below what the record names.
///
/// Call before anything is created: a refused start changes nothing.
pub fn refuse_older_vote_log(
    vote_log_path: &Path,
    operator_floor: Option<u64>,
) -> io::Result<()> {
    let Some(loss) = load_vote_record_loss(vote_log_path)? else {
        return Ok(());
    };
    let log = load_vote_log_or_empty(vote_log_path)?;
    let new_key = load_new_key(vote_log_path)?;
    let unknown = log.vote_floor == n42_consensus::VOTE_FLOOR_UNKNOWN;
    let no_record = log.is_empty() && !new_key;
    let older = match loss {
        // View 1 says nothing: a first start without a floor abstains there,
        // and the next one may state that the key is new (floor 0).
        VoteRecordLoss::Abstaining(known) => {
            !(unknown || no_record || log.vote_floor >= known || (new_key && known <= 1))
        }
        VoteRecordLoss::Floor(floor) => !(unknown || no_record || log.vote_floor >= floor),
    };
    let refuse = |what: String| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{what} ({} beside it: {loss:?}). {NEW_DIRECTORY_HELP}",
                VOTE_RECORD_LOSS_FILE
            ),
        ))
    };
    if older {
        return refuse(format!(
            "the vote log {} is older than the loss of this key's vote record: it does not hold what the key signed after it",
            vote_log_path.display()
        ));
    }
    let least = match loss {
        VoteRecordLoss::Abstaining(known) if known > 1 => known.saturating_add(1),
        VoteRecordLoss::Abstaining(_) => 0,
        VoteRecordLoss::Floor(floor) => floor,
    };
    // A floor collected here once lies above the views known at that start.
    let collected = load_wait(vote_log_path)?.map_or(0, |wait| wait.least);
    let least = match collected {
        0 | 1 => least,
        collected => least.max(collected),
    };
    match operator_floor {
        Some(floor) if (unknown || no_record) && floor < least => refuse(format!(
            "vote floor {floor} was given, but this key needs {least} or more"
        )),
        _ => Ok(()),
    }
}

/// [`FileVoteLog::mark_journal_open`] on a log that nobody has open: a handle opened
/// before would go on writing the replaced file.
pub fn record_journal_open(vote_log_path: &Path) -> io::Result<()> {
    FileVoteLog::open(vote_log_path.to_owned())?.mark_journal_open()
}

/// AM43 rule 7: the operator floor knob. The name is shared with the test
/// harnesses; keep it exactly.
pub const VOTE_FLOOR_ENV: &str = "N42_CONSENSUS_VOTE_FLOOR";

/// v1.4: the command-line alias of [`VOTE_FLOOR_ENV`].
pub const VOTE_FLOOR_FLAG: &str = "--consensus.vote-floor";

static VOTE_FLOOR_FROM_FLAG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// Records the floor given as [`VOTE_FLOOR_FLAG`]. Called once, before the
/// node starts; a second call is refused.
pub fn set_operator_vote_floor_flag(floor: u64) -> io::Result<()> {
    VOTE_FLOOR_FROM_FLAG.set(floor).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{VOTE_FLOOR_FLAG} given twice"),
        )
    })
}

/// Removes [`VOTE_FLOOR_FLAG`] (`--consensus.vote-floor N` or
/// `--consensus.vote-floor=N`) from the command line, which reth's parser
/// does not know, and returns the remaining arguments and the floor.
pub fn take_vote_floor_flag(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<(Vec<std::ffi::OsString>, Option<u64>)> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    let parse = |value: &str| {
        value.trim().parse::<u64>().map_err(|e| {
            invalid(format!(
                "{VOTE_FLOOR_FLAG} {value:?} is not a view number: {e}"
            ))
        })
    };
    let mut rest = Vec::new();
    let mut floor = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg.to_str();
        let value = match text {
            Some(text) if text == VOTE_FLOOR_FLAG => {
                let value = args
                    .next()
                    .ok_or_else(|| invalid(format!("{VOTE_FLOOR_FLAG} needs a view number")))?;
                let value = value
                    .into_string()
                    .map_err(|_| invalid(format!("{VOTE_FLOOR_FLAG} needs a view number")))?;
                parse(&value)?
            }
            Some(text)
                if text.starts_with(VOTE_FLOOR_FLAG)
                    && text[VOTE_FLOOR_FLAG.len()..].starts_with('=') =>
            {
                parse(&text[VOTE_FLOOR_FLAG.len() + 1..])?
            }
            _ => {
                rest.push(arg);
                continue;
            }
        };
        if floor.replace(value).is_some() {
            return Err(invalid(format!("{VOTE_FLOOR_FLAG} given twice")));
        }
    }
    Ok((rest, floor))
}

/// Reads [`VOTE_FLOOR_ENV`]. Unset or empty is `None`; anything but a view
/// number is an error (a typo must not silently drop the floor).
fn vote_floor_env() -> io::Result<Option<u64>> {
    match std::env::var(VOTE_FLOOR_ENV) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => value.trim().parse::<u64>().map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{VOTE_FLOOR_ENV}={value:?} is not a view number: {e}"),
            )
        }),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidInput, e.to_string())),
    }
}

/// CP1 ruling 3 (n42-rs `docs/CP1_CHECKPOINT_START.md` section 6): a node
/// started from a checkpoint bundle without its journal may vote only with a
/// floor of at least `q + 2`, where `q` is the highest view of any verified
/// certificate in the bundle. The bundle proves the fleet reached view `q`,
/// so this key may have signed up to `q + 1`. Abstaining stays allowed; a
/// journal that already holds a floor keeps it.
pub fn check_cp1_vote_floor(
    plan: VoteFloorPlan,
    journal: JournalState,
    cp1_q: Option<u64>,
) -> Result<(), String> {
    let (Some(q), VoteFloorPlan::Floor(floor)) = (cp1_q, plan) else {
        return Ok(());
    };
    // A journal that only ever abstained holds no floor either, nor does a log
    // that only carries the new-key marker.
    if let JournalState::Present(record) = journal
        && record.vote_floor != n42_consensus::VOTE_FLOOR_UNKNOWN
        && !record.is_empty()
    {
        return Ok(());
    }
    let bound = q.saturating_add(2);
    if floor < bound {
        return Err(format!(
            "CP1: vote floor {floor} is below q + 2 = {bound} (q = {q}, the highest certificate view in the bundle); refusing to start"
        ));
    }
    Ok(())
}

/// The operator floor: [`VOTE_FLOOR_FLAG`] or [`VOTE_FLOOR_ENV`]. Both may
/// be given only with the same value.
pub fn operator_vote_floor_from_env() -> io::Result<Option<u64>> {
    refuse_sentinel_floor(combine_operator_floor(
        VOTE_FLOOR_FROM_FLAG.get().copied(),
        vote_floor_env()?,
    )?)
}

/// The journal's "no floor known" value is the largest view: given as a
/// floor it would be journalled as "abstaining" and later be replaced.
fn refuse_sentinel_floor(floor: Option<u64>) -> io::Result<Option<u64>> {
    if floor == Some(n42_consensus::VOTE_FLOOR_UNKNOWN) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the operator vote floor must be below 18446744073709551615, which the journal uses for \"no floor known\"",
        ));
    }
    Ok(floor)
}

fn combine_operator_floor(flag: Option<u64>, env: Option<u64>) -> io::Result<Option<u64>> {
    match (flag, env) {
        (Some(flag), Some(env)) if flag != env => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{VOTE_FLOOR_FLAG} {flag} and {VOTE_FLOOR_ENV}={env} disagree"),
        )),
        (flag, env) => Ok(flag.or(env)),
    }
}

/// AM43: how a start sets the vote floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteFloorPlan {
    /// No floor beyond the journal's vote clocks.
    None,
    /// This floor; journal it before consensus starts.
    Floor(u64),
    /// AM43 interim: no floor source. Journal
    /// [`n42_consensus::VOTE_FLOOR_UNKNOWN`] and abstain: nothing is signed,
    /// Timeouts included.
    Abstain,
}

/// AM43 (interim rule, until W0 comes from the nonce-signed status
/// extension). The operator floor is the only floor source for a missing
/// journal; it is raised by a floor the journal already holds, never
/// lowered. Without it a missing journal abstains when `abstain_path`
/// (a Profile-1 validator in a set with other members), and a journal that
/// recorded an abstaining start abstains again.
pub fn plan_vote_floor(
    journal: JournalState,
    operator_floor: Option<u64>,
    abstain_path: bool,
) -> VoteFloorPlan {
    let stored = match journal {
        JournalState::Present(record) => record.vote_floor,
        JournalState::Missing => 0,
    };
    let unknown = stored == n42_consensus::VOTE_FLOOR_UNKNOWN;
    match operator_floor {
        Some(floor) if unknown => VoteFloorPlan::Floor(floor),
        Some(floor) => VoteFloorPlan::Floor(floor.max(stored)),
        None if unknown => VoteFloorPlan::Abstain,
        None if journal == JournalState::Missing && abstain_path => VoteFloorPlan::Abstain,
        None if stored > 0 => VoteFloorPlan::Floor(stored),
        None => VoteFloorPlan::None,
    }
}

/// A start writes its first snapshot before anything is signed, so a vote log that
/// names a vote beside no snapshot has lost it. Timeouts alone do not refuse: their
/// floor is restored.
/// Call before anything is written.
pub fn refuse_votes_without_snapshot(
    vote_log_path: &Path,
    snapshot: Option<&ConsensusSnapshot>,
) -> io::Result<()> {
    if snapshot.is_some() {
        return Ok(());
    }
    let record = load_vote_log_or_empty(vote_log_path)?;
    if record.last_voted_view == 0 && record.last_commit_voted_view == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "vote log records R1 view {} / R2 view {} but no consensus snapshot exists; refusing unsafe fresh start",
            record.last_voted_view, record.last_commit_voted_view
        ),
    ))
}

/// A Profile-1 validator that lost its vote log but not its snapshot does not
/// start on an operator floor: what the key signed after the snapshot is
/// unknown, and nothing here can check the floor against it. Without an
/// operator floor the start goes on: it abstains and collects its floor from
/// view reports (AM43, V14-1), and that floor bounds what the key signed. It
/// signs again once it holds a commit above that floor (ruling 52 (h)).
/// Call before the vote log is opened (opening creates it).
///
/// Lost: the file is absent (every start creates it before the first snapshot can be
/// saved), or empty, or all zero without an older marker that says why, also when an
/// earlier start found it so; or the log holds no vote and an earlier start abstained on
/// it ([`n42_consensus::VOTE_FLOOR_UNKNOWN`]) without collecting a floor, whatever the
/// snapshot records, because the key may have voted after it; or the log holds no
/// vote and no floor while the snapshot records votes. A collected floor in the log
/// ends it.
pub fn refuse_floor_for_lost_vote_log(
    vote_log_path: &Path,
    operator_floor: Option<u64>,
    snapshot: Option<&ConsensusSnapshot>,
) -> io::Result<()> {
    let (Some(floor), Some(snapshot)) = (operator_floor, snapshot) else {
        return Ok(());
    };
    let absent = holds_no_record(vote_log_path)?;
    let voted = snapshot
        .last_voted_view
        .max(snapshot.last_commit_voted_view);
    if !absent {
        let log = load_vote_log(vote_log_path)?;
        let no_vote = log.last_voted_view == 0 && log.last_commit_voted_view == 0;
        let abstained = log.vote_floor == n42_consensus::VOTE_FLOOR_UNKNOWN;
        let lost_votes = voted > 0 && log.vote_floor == 0;
        if !no_vote || !(abstained || lost_votes) {
            return Ok(());
        }
    }
    let lost = if absent {
        "missing, empty or all zero"
    } else {
        "it holds no vote and no floor, or an earlier start abstained on it"
    };
    Err(floor_beside_snapshot_error(
        vote_log_path,
        floor,
        lost,
        snapshot.current_view,
        voted,
    ))
}

/// Why no floor is accepted for a lost vote log beside a snapshot, and what to do.
fn floor_beside_snapshot_error(
    vote_log_path: &Path,
    floor: u64,
    lost: &str,
    snapshot_view: u64,
    voted: u64,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "vote floor {floor} was given, but the vote log {} is lost ({lost}) while the consensus snapshot is there (view {snapshot_view}, last vote {voted}): what this key signed after the snapshot is unknown, and the floor cannot be checked against it. No floor is accepted in this data directory. With more than one validator, start here WITHOUT a floor: the node abstains and collects one from the view reports of the other members, 2f+1 of them, if the start has --consensus.floor-from-reports. If {} is there, move it away first: a start without that floor is refused while the file is there; the start without one does not need it. If too few answer (a member that lost its own vote record sends no report), or for a single validator: {NEW_DIRECTORY_HELP}. {START_OVER_HELP}",
            vote_log_path.display(),
            vote_floor_request_path(vote_log_path).display(),
        ),
    )
}

/// The traces of taking part that a start finds beside its vote log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoredViews {
    /// The highest view of a stored block or of a certificate for one; `None`
    /// when nothing above genesis is stored.
    pub block: Option<u64>,
    /// The highest view that a stored header names or a stored certificate leads
    /// to (0: none). Unlike `block` without the view a journal record was filed
    /// under: that one was the sender's claim before pushed views were bounded, and
    /// a floor taken from it could silence this key for good.
    pub named: u64,
    /// The highest view this member entered by its entry record, or timed out
    /// in by its timeout-count record (0: neither). Both are written only when the
    /// key is about to sign, or on entering a view above 1, so view 1 counts.
    pub entered: u64,
    /// The entry record or the timeout-count record is there and does not read, or
    /// not completely: it may have named a higher view.
    pub damaged: bool,
    /// The view of the consensus snapshot; `None` without one. A snapshot is also
    /// written by a member that signed nothing, so view 1 there is no trace.
    pub snapshot: Option<u64>,
}

impl StoredViews {
    /// The view a floor from view reports must cover (rule 5e).
    pub fn for_reports_floor(&self) -> u64 {
        self.named.max(self.reached())
    }

    /// The highest view that this member was in or stores something of.
    pub fn followed(&self) -> u64 {
        self.for_reports_floor().max(self.block.unwrap_or(0))
    }

    /// The highest view that this member is known to have been in.
    fn reached(&self) -> u64 {
        let snapshot = self.snapshot.filter(|view| *view > 1).unwrap_or(0);
        // The first entry record is written in view 1.
        self.entered.max(snapshot).max(u64::from(self.damaged))
    }
}

/// What [`check_stored_views`] makes of a start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedStart {
    /// The journal to plan the floor with.
    pub journal: JournalState,
    /// No vote at or below this view (0: no limit).
    pub hold_through: u64,
}

impl CheckedStart {
    /// `plan`, raised to [`Self::hold_through`]. An abstaining node stays one.
    pub fn hold(self, plan: VoteFloorPlan) -> VoteFloorPlan {
        match plan {
            VoteFloorPlan::Floor(floor) => VoteFloorPlan::Floor(floor.max(self.hold_through)),
            VoteFloorPlan::None if self.hold_through > 0 => {
                VoteFloorPlan::Floor(self.hold_through)
            }
            _ => plan,
        }
    }
}

/// V14-1 items 5a and 5b (devlog-294): a start without a vote record holds its
/// operator floor against every other trace that the member took part, and refuses
/// one that is not above the highest view found, floor 0 included. "Floor 0" states
/// that no key of the chain ever signed; a start script that still carries it
/// says so again after the record is lost. No record: the journal is missing, or
/// an earlier start abstained on it without collecting a floor. A record that is
/// written only when the key signs is a trace whatever its view, view 1 included.
///
/// The new-key marker ends with the first signature, so blocks beside it were only
/// followed. The start goes on and does not vote up to the highest view that it
/// reached or stores; a member that is really new loses those views only. If the
/// blocks or a record of the views entered cannot be read, a log with nothing but the
/// marker counts as no record: a floor is checked, and a start without one abstains.
/// Beside a snapshot no floor is accepted then, as for any lost log
/// ([`refuse_floor_for_lost_vote_log`]). A start with any other record is not
/// checked, nor is one that has no record and no floor.
///
/// An error of `stored` (an unreadable header, or one without a view) refuses
/// every floor. The check finds a wrong floor, it does not prove a right one: the
/// key may have signed above everything stored here.
///
/// The refused floor's request ([`begin_vote_floor_request`]) is dropped when the
/// node can start without a floor and abstain (`abstain_path`): it was
/// never journalled, and nothing was signed under it. Otherwise it stays, so
/// that no start without a floor votes.
pub fn check_stored_views(
    vote_log_path: &Path,
    journal: JournalState,
    operator_floor: Option<u64>,
    abstain_path: bool,
    stored: impl FnOnce() -> Result<StoredViews, String>,
) -> io::Result<CheckedStart> {
    let unchecked = |journal| CheckedStart {
        journal,
        hold_through: 0,
    };
    let marked_new = match journal {
        JournalState::Missing => false,
        JournalState::Present(record) if record.is_empty() => true,
        JournalState::Present(record)
            if record.vote_floor == n42_consensus::VOTE_FLOOR_UNKNOWN =>
        {
            false
        }
        JournalState::Present(_) => {
            // Floor 0, raised since: the marker says as much as beside no floor. The
            // first signature has ended it.
            if !load_new_key(vote_log_path)? {
                return Ok(unchecked(journal));
            }
            return Ok(CheckedStart {
                journal,
                hold_through: stored().map_or(0, |views| views.followed()),
            });
        }
    };
    if operator_floor.is_none() && !marked_new {
        return Ok(unchecked(journal));
    }
    let stored = stored();
    if marked_new
        && let Ok(views) = &stored
        && !views.damaged
    {
        return Ok(CheckedStart {
            journal,
            hold_through: views.followed(),
        });
    }
    let Some(floor) = operator_floor else {
        // A marked empty log, and what lies beside it cannot be read.
        if abstain_path {
            tracing::warn!(target: "n42::cl::vote_log", ?stored, "the vote log says that this key starts new, but what is stored here cannot be read whole; it counts as no vote record");
            return Ok(unchecked(JournalState::Missing));
        }
        let views = stored.map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the highest view of the blocks stored here cannot be read ({error})"),
            )
        })?;
        return Ok(CheckedStart {
            journal,
            hold_through: views.block.unwrap_or(0).max(views.reached()),
        });
    };
    let reason = match stored {
        Ok(StoredViews {
            snapshot: Some(view),
            ..
        }) if marked_new && abstain_path => {
            finish_vote_floor_request(vote_log_path)?;
            return Err(floor_beside_snapshot_error(
                vote_log_path,
                floor,
                "it says that this key starts new, but what is stored here cannot be read whole",
                view,
                0,
            ));
        }
        Ok(mut views) => {
            if !abstain_path {
                // Such a node's floor is raised to the snapshot's view instead
                // ([`raise_floor_to_snapshot`]).
                views.snapshot = None;
            }
            let highest = views.block.unwrap_or(0).max(views.reached());
            if floor > highest || highest == 0 {
                return Ok(unchecked(match marked_new {
                    true => JournalState::Missing,
                    false => journal,
                }));
            }
            let found = if views.block == Some(highest) {
                "stores a block or certificate of"
            } else {
                "holds a record that this key was in"
            };
            let damaged = match views.damaged {
                true => {
                    " (view_entry.bin or timeout_count.bin is damaged and may have named a higher one)"
                }
                false => "",
            };
            let least = highest.saturating_add(1);
            format!(
                "this node {found} view {highest}{damaged}; the least accepted floor is {least}. View {highest} is only the least that is known: give a floor above every view that this key may ever have signed in. The member then casts no vote and makes no proposal up to the floor, and sends no view report until a certificate covers it. Do this for ONE member at a time, and for the next one only when this member's lock on disk is above the highest committed view seen at its start. It works while there is no consensus snapshot (consensus_state.json) here; beside one every floor is refused"
            )
        }
        Err(error) => format!(
            "the highest view of the blocks stored here cannot be read ({error}), so no floor can be checked here"
        ),
    };
    let ways_out = if abstain_path {
        finish_vote_floor_request(vote_log_path)?;
        " Start without a floor: the node abstains until it has collected one from the other members and holds a commit above it. If too few answer, or that commit never comes:"
    } else {
        " To recover:"
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "vote floor {floor} was given, but there is no vote record beside {} and {reason}. Floor 0 is only for the very first start of a new chain: remove it from the start script afterwards.{ways_out} {NEW_DIRECTORY_HELP}. {START_OVER_HELP}",
            vote_log_path.display()
        ),
    ))
}

/// A start whose vote log is lost (absent, empty or all zero) but whose
/// snapshot is there: the vote log held the only copy of the last Timeout
/// view, and the snapshot shows that this key reached `snapshot_view`. The
/// operator floor is raised to that view, so the node does not vote where it
/// may have timed out or voted. It cannot cover views after the last
/// snapshot: the operator floor must, and a Profile-1 validator does not
/// start on one ([`refuse_floor_for_lost_vote_log`]). A first start has no
/// snapshot, and a journal that is present is not touched.
pub fn raise_floor_to_snapshot(
    plan: VoteFloorPlan,
    journal: JournalState,
    snapshot_view: Option<u64>,
) -> VoteFloorPlan {
    match (plan, journal, snapshot_view) {
        (VoteFloorPlan::Floor(floor), JournalState::Missing, Some(view)) => {
            VoteFloorPlan::Floor(floor.max(view))
        }
        _ => plan,
    }
}

// ── The operator floor asked for by a start, until the journal holds it ─────
//
// The floor reaches the vote log late in a start, long after the vote log is
// created. A process killed in between left no trace of the floor it was
// given: the next plain start voted with the journal's older floor, or
// abstained and took a floor from view reports. The request is therefore
// recorded first, in `vote_floor_request` beside the vote log, and a start
// without a floor at least that high refuses while the journal lacks it.
// Clients before this change ignore the file. A kill before the request is
// recorded still leaves no trace.

const VOTE_FLOOR_REQUEST_TAG: &str = "N42-VOTE-FLOOR-REQUEST ";

/// File name of the recorded operator floor request, beside the vote log.
pub const VOTE_FLOOR_REQUEST_FILE: &str = "vote_floor_request";

/// The recorded operator floor request beside the vote log.
pub fn vote_floor_request_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name(VOTE_FLOOR_REQUEST_FILE)
}

/// The floor an earlier start was given, if it is still recorded. A file
/// that does not read as one request is an error, never "none".
pub fn load_vote_floor_request(vote_log_path: &Path) -> io::Result<Option<u64>> {
    let path = vote_floor_request_path(vote_log_path);
    let text = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    text.strip_prefix(VOTE_FLOOR_REQUEST_TAG)
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|view| view.parse().ok())
        .map(Some)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "vote floor request {} is damaged: an earlier start was given a vote floor that may not be journalled. Move the file away and start with {VOTE_FLOOR_FLAG}, never without it and never below any floor given to this node before; {FLOOR_HELP}",
                    path.display()
                ),
            )
        })
}

/// Called after [`classify_journal`] and before the vote log is opened.
/// Refuses a start that would leave behind a floor an earlier start was given
/// and never journalled; otherwise records `operator_floor` durably when the
/// journal does not hold it yet. [`finish_vote_floor_request`] ends it.
pub fn begin_vote_floor_request(
    vote_log_path: &Path,
    journal: JournalState,
    operator_floor: Option<u64>,
) -> io::Result<()> {
    let journalled = match journal {
        JournalState::Present(record)
            if record.vote_floor != n42_consensus::VOTE_FLOOR_UNKNOWN =>
        {
            record.vote_floor
        }
        _ => 0,
    };
    let requested = load_vote_floor_request(vote_log_path)?;
    if let Some(requested) = requested.filter(|floor| *floor > journalled)
        && operator_floor.is_none_or(|floor| floor < requested)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "an earlier start was given vote floor {requested} and stopped before journalling it (the journal holds {}); start with {VOTE_FLOOR_FLAG} {requested} or higher (or {VOTE_FLOOR_ENV}). Only if {requested} was a mistake: nothing was signed under it, so move {} away and start with the right floor, never without one and never below any other floor given to this node before; {FLOOR_HELP}",
                match journal {
                    JournalState::Missing => "no record".to_owned(),
                    JournalState::Present(_) if journalled == 0 => "no floor".to_owned(),
                    JournalState::Present(_) => format!("floor {journalled}"),
                },
                vote_floor_request_path(vote_log_path).display(),
            ),
        ));
    }
    match operator_floor.filter(|floor| *floor > journalled) {
        Some(floor) if requested == Some(floor) => Ok(()),
        Some(floor) => {
            let path = vote_floor_request_path(vote_log_path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("tmp");
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(format!("{VOTE_FLOOR_REQUEST_TAG}{floor}\n").as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)?;
            n42_jmt::snapshot::sync_parent_directory(&path)
        }
        // Journalled already: a start stopped between the two steps.
        None if requested.is_some() => finish_vote_floor_request(vote_log_path),
        None => Ok(()),
    }
}

/// Drops the request once the journal holds the floor.
pub fn finish_vote_floor_request(vote_log_path: &Path) -> io::Result<()> {
    let path = vote_floor_request_path(vote_log_path);
    match std::fs::remove_file(&path) {
        Ok(()) => n42_jmt::snapshot::sync_parent_directory(&path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Reads the persisted `(last_r1_view, last_r2_view)`. See [`load_vote_log`].
pub fn load_last_vote_views(path: &Path) -> io::Result<(u64, u64)> {
    load_vote_log(path).map(|r| (r.last_voted_view, r.last_commit_voted_view))
}

/// Backwards-compatible R1-only accessor used by existing diagnostics/tests.
pub fn load_last_voted_view(path: &Path) -> io::Result<u64> {
    load_last_vote_views(path).map(|(prepare_view, _)| prepare_view)
}

/// Path of the durable lock kept beside the vote log.
pub fn durable_lock_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name("locked_qc.bin")
}

/// Loads the lock recorded before the last R2 vote, if any. An unreadable file
/// is an error: guessing here could release a lock a CommitVote relied on.
pub fn load_durable_lock(vote_log_path: &Path) -> io::Result<Option<QuorumCertificate>> {
    Ok(load_durable_lock_record(vote_log_path)?.map(|(qc, _)| qc))
}

/// AM50 1b (FINAL sha256
/// c905a263d95851a17bdfc1ad890b830474d6b70745aa08a2aaa4cb01900d625f), with
/// n42-52's format ruling: `locked_qc.bin` is
/// `"N42L" | blake3(payload) | payload` with `payload = bincode(QC)` (the
/// pin's layout, which Profile 1 and every non-native profile keep writing
/// byte for byte) or, on native, `bincode(QC) ‖ "N42X" ‖ bincode(LockExt)`.
/// The checksum covers the whole payload; the pin's decoder
/// (`bincode::deserialize`, trailing bytes allowed) reads the QC and
/// ignores the extension.
const LOCK_EXT_TAG: &[u8; 4] = b"N42X";
const LOCK_EXT_VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
struct LockExtWire {
    version: u8,
    changes_hash: Option<B256>,
    unverified_at_restore: bool,
    epoch_carried: bool,
    never_fails: bool,
}

/// Writes `qc` as the durable lock beside the vote log. For a directory whose member
/// doesn't run; a running one uses [`FileVoteLog`].
pub(crate) fn write_durable_lock(vote_log_path: &Path, qc: &QuorumCertificate) -> io::Result<()> {
    let bytes = encode_durable_lock(qc, None).map_err(io::Error::other)?;
    write_lock_file(&durable_lock_path(vote_log_path), &bytes)
}

fn write_lock_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp_path = path.with_extension("bin.tmp");
    let mut tmp = File::create(&tmp_path)?;
    tmp.write_all(bytes)?;
    tmp.sync_data()?;
    drop(tmp);
    std::fs::rename(&tmp_path, path)?;
    n42_jmt::snapshot::sync_parent_directory(path)
}

/// The bytes of `locked_qc.bin` for `qc` with the extension `ext`
/// (`None`: the plain record).
pub fn encode_durable_lock(
    qc: &QuorumCertificate,
    ext: Option<&n42_consensus::DurableLockExt>,
) -> Result<Vec<u8>, bincode::Error> {
    let mut payload = bincode::serialize(qc)?;
    if let Some(ext) = ext {
        payload.extend_from_slice(LOCK_EXT_TAG);
        payload.extend_from_slice(&bincode::serialize(&LockExtWire {
            version: LOCK_EXT_VERSION,
            changes_hash: ext.changes_hash,
            unverified_at_restore: ext.unverified_at_restore,
            epoch_carried: ext.epoch_carried,
            never_fails: ext.never_fails,
        })?);
    }
    let mut bytes = Vec::with_capacity(DURABLE_LOCK_MAGIC.len() + 32 + payload.len());
    bytes.extend_from_slice(DURABLE_LOCK_MAGIC);
    bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
    bytes.extend_from_slice(&payload);
    Ok(bytes)
}

/// The durable lock and its extension. A damaged frame (magic, checksum,
/// QC) is an error as before; an extension that does not decode or has
/// an unknown version reads as [`n42_consensus::RestoredLockExt::Unreadable`].
pub fn load_durable_lock_record(
    vote_log_path: &Path,
) -> io::Result<Option<(QuorumCertificate, n42_consensus::RestoredLockExt)>> {
    let path = durable_lock_path(vote_log_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("durable lock {}: {reason}", path.display()),
        )
    };
    let body = bytes
        .strip_prefix(DURABLE_LOCK_MAGIC)
        .ok_or_else(|| invalid("bad magic"))?;
    if body.len() < 32 {
        return Err(invalid("truncated"));
    }
    let (checksum, encoded) = body.split_at(32);
    if blake3::hash(encoded).as_bytes() != checksum {
        return Err(invalid("checksum mismatch"));
    }
    let mut cursor = io::Cursor::new(encoded);
    let qc: QuorumCertificate =
        bincode::deserialize_from(&mut cursor).map_err(|e| invalid(&e.to_string()))?;
    let rest = &encoded[cursor.position() as usize..];
    Ok(Some((qc, decode_lock_ext(rest))))
}

fn decode_lock_ext(rest: &[u8]) -> n42_consensus::RestoredLockExt {
    use n42_consensus::{DurableLockExt, RestoredLockExt};
    if rest.is_empty() {
        return RestoredLockExt::Absent;
    }
    let Some(body) = rest.strip_prefix(LOCK_EXT_TAG) else {
        return RestoredLockExt::Unreadable;
    };
    match bincode::deserialize::<LockExtWire>(body) {
        Ok(wire) if wire.version == LOCK_EXT_VERSION => RestoredLockExt::Present(DurableLockExt {
            changes_hash: wire.changes_hash,
            unverified_at_restore: wire.unverified_at_restore,
            epoch_carried: wire.epoch_carried,
            never_fails: wire.never_fails,
        }),
        _ => RestoredLockExt::Unreadable,
    }
}

/// The lock a restart honours ([`higher_lock`] of the two copies), or why the
/// start is refused (lock-journal guard).
///
/// The lock and the vote journal are separate files, each checked only for
/// its own integrity. Every CommitVote path writes, in this order: the
/// in-memory lock moved to the PrepareQC of the vote's view (`process_prepare_qc`,
/// the leader's `try_form_prepare_qc`), then `locked_qc.bin` (temp file,
/// fdatasync, rename, directory fsync), then the R2 watermark in the vote
/// log, then the signature. A crash anywhere in that sequence leaves a lock
/// at or above the journal's R2 watermark, and the snapshot is written from
/// the in-memory state, whose lock is never below its own R2 watermark.
///
/// INVARIANT this guard relies on (coordinator 2026-12-14): the lock is
/// durable before the R2 watermark, and the snapshot's clocks rise only
/// after it. Both CommitVote paths, follower (`process_prepare_qc`) and
/// leader (`try_form_prepare_qc` → `cast_leader_commit_self_vote`), and the
/// held Profile-1 re-entry, go through `persist_before_commit_vote`
/// (n42-consensus `state_machine.rs`), which writes `locked_qc.bin` before
/// `record_commit_vote` on the engine thread. Any change to that order, a
/// new CommitVote path that skips it, or a snapshot writer on another thread
/// must redo the crash analysis (devlog-282), or this guard can refuse an
/// honest member after a power loss. So
/// a lock below `last_commit_voted_view` only comes from a lowered copy (a
/// partial restore from an old backup). Such a node would honour a lock
/// older than the block it commit-voted and could sign a Round-1 vote for a
/// sibling of it, so it does not start.
///
/// The two copies at the same view with different blocks cannot both be
/// genuine (one view certifies one block), so that start is refused too. The
/// vote journal records views only, not the commit-voted block, so the lock's
/// block cannot be compared with the journal's (follow-up: journal the
/// commit-voted block hash).
///
/// Starts that never reach this: a first start without a snapshot (fresh, or
/// the CP1 cutover adopting its anchor QC through the engine's QC jump). Starts
/// that pass it: a missing journal (watermarks 0; the operator floor is a
/// separate vote floor and never enters `last_commit_voted_view`); a follower
/// (it never signs, so its R2 watermark stays 0); a member rebuilt from a
/// bootstrap bundle (`bootstrap.rs`: lock = the bundle's lock, R2 watermark =
/// its view). A deleted `locked_qc.bin` under a journal with a CommitVote above
/// the snapshot's lock is refused: the error tells the operator not to delete
/// files or lower the floor, and to start the member in a new data directory.
///
/// Unsupported: consensus state written before cacc66e9 (2026-11-02, the
/// lock made durable before the R2 record) or migrated from a pre-v5
/// snapshot or an 8-byte vote log. Those migrations set the R2 watermark to
/// the R1 watermark, which is normally above the lock, and older binaries
/// wrote the R2 record without `locked_qc.bin`; such a data directory can be
/// refused with no tampering; the member starts in a new data directory.
pub fn restart_lock(
    snapshot_lock: QuorumCertificate,
    durable_lock: Option<QuorumCertificate>,
    last_commit_voted_view: u64,
) -> Result<QuorumCertificate, String> {
    let rebuild = format!(
        "consensus state inconsistent — do not delete files or lower the floor, and never put a copy \
         back; {NEW_DIRECTORY_HELP}"
    );
    if let Some(durable) = &durable_lock
        && durable.view == snapshot_lock.view
        && durable.view > 0
        && durable.block_hash != snapshot_lock.block_hash
    {
        return Err(format!(
            "refusing start: the snapshot lock and the durable lock (locked_qc.bin) are both at view {} \
             but certify different blocks ({} and {}); {rebuild}",
            durable.view, snapshot_lock.block_hash, durable.block_hash
        ));
    }
    let lock = higher_lock(snapshot_lock, durable_lock);
    if lock.view < last_commit_voted_view {
        return Err(format!(
            "refusing start: the restored lock is at view {} (block {}) but the vote journal records a \
             CommitVote in view {last_commit_voted_view}; a lock below the last CommitVote view is never \
             written by this node; {rebuild}",
            lock.view, lock.block_hash
        ));
    }
    Ok(lock)
}

/// Ruling 60, amendment 1, point 3 (ii): the lock file is on disk before the
/// first CommitVote is recorded, so a vote log that names one beside no lock
/// file has lost it, whatever the snapshot's lock is. Round-1 votes and Timeouts
/// alone need none. Call before anything is written.
pub fn refuse_missing_lock_file(vote_log_path: &Path) -> Result<(), String> {
    let voted = load_vote_log_or_empty(vote_log_path)
        .map_err(|error| error.to_string())?
        .last_commit_voted_view;
    let lock = load_durable_lock(vote_log_path).map_err(|error| error.to_string())?;
    if voted == 0 || lock.is_some() {
        return Ok(());
    }
    Err(format!(
        "the vote log records a CommitVote in view {voted} but the durable lock {} is missing; do not \
         delete files, and never put a copy back; {NEW_DIRECTORY_HELP}",
        durable_lock_path(vote_log_path).display()
    ))
}

/// Picks the lock a restart must honour.
pub fn higher_lock(
    snapshot_lock: QuorumCertificate,
    durable_lock: Option<QuorumCertificate>,
) -> QuorumCertificate {
    match durable_lock {
        Some(lock) if lock.view > snapshot_lock.view => lock,
        _ => snapshot_lock,
    }
}

// ── Timeout-count journal: the back-off count of the last Timeout ───────────
//
// `timeout_count.bin` beside the vote log: one 32-byte record, overwritten in
// place and fdatasync'd before the Timeout watermark of a counted timer expiry
// (so before the Timeout is signed):
//
//   magic "N42C" | version u8 | 3 zero bytes | view u64 LE | count u32 LE |
//   blake3(first 20 bytes)[..12]
//
// Liveness only: it sizes the first view timer after a restart. A missing,
// torn or damaged record reads as absent (the snapshot's count is used) and
// never refuses the start. The vote log keeps its 8/16/24/32-byte formats.

const TIMEOUT_COUNT_MAGIC: &[u8; 4] = b"N42C";
const TIMEOUT_COUNT_VERSION: u8 = 1;
const TIMEOUT_COUNT_BODY: usize = 20;
const TIMEOUT_COUNT_BYTES: usize = 32;

/// Path of the timeout-count journal beside the vote log.
pub fn timeout_count_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name("timeout_count.bin")
}

fn encode_timeout_count(view: u64, count: u32) -> [u8; TIMEOUT_COUNT_BYTES] {
    let mut record = [0u8; TIMEOUT_COUNT_BYTES];
    record[..4].copy_from_slice(TIMEOUT_COUNT_MAGIC);
    record[4] = TIMEOUT_COUNT_VERSION;
    record[8..16].copy_from_slice(&view.to_le_bytes());
    record[16..20].copy_from_slice(&count.to_le_bytes());
    let checksum = blake3::hash(&record[..TIMEOUT_COUNT_BODY]);
    record[TIMEOUT_COUNT_BODY..].copy_from_slice(&checksum.as_bytes()[..12]);
    record
}

fn decode_timeout_count(bytes: &[u8]) -> Option<(u64, u32)> {
    if bytes.len() != TIMEOUT_COUNT_BYTES
        || &bytes[..4] != TIMEOUT_COUNT_MAGIC
        || bytes[4] != TIMEOUT_COUNT_VERSION
        || blake3::hash(&bytes[..TIMEOUT_COUNT_BODY]).as_bytes()[..12]
            != bytes[TIMEOUT_COUNT_BODY..]
    {
        return None;
    }
    let view = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let count = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
    Some((view, count))
}

/// Whether the timeout-count record is there and does not read.
pub fn timeout_count_damaged(vote_log_path: &Path) -> bool {
    match std::fs::read(timeout_count_path(vote_log_path)) {
        Ok(bytes) => decode_timeout_count(&bytes).is_none(),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Reads the timeout-count journal beside `vote_log_path`: the view of the
/// last counted timer expiry whose Timeout was journalled, and the back-off
/// count after it. `None` when absent, unreadable, torn or damaged (logged);
/// the caller then keeps the snapshot's count.
pub fn load_timeout_count(vote_log_path: &Path) -> Option<(u64, u32)> {
    let path = timeout_count_path(vote_log_path);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let record = decode_timeout_count(&bytes);
            if record.is_none() {
                tracing::warn!(target: "n42::cl::sync", path = %path.display(), len = bytes.len(), "timeout-count journal damaged; using the snapshot's back-off count");
            }
            record
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(target: "n42::cl::sync", path = %path.display(), %error, "timeout-count journal unreadable; using the snapshot's back-off count");
            None
        }
    }
}

/// Persistent file-backed vote log: four fields, overwritten in place, and in a
/// started directory a marker behind them that stays ([`record_started`]). A record
/// that ends what the marker says replaces the file (see `record_at`).
/// It also writes the v1.4 entry record (`view_entry.bin`, see
/// [`crate::view_entry`]) through the same I/O seam.
pub struct FileVoteLog {
    path: PathBuf,
    file: Mutex<LogFile>,
    /// The write and sync calls of the vote log and the entry record.
    io: std::sync::Arc<dyn crate::view_entry::JournalIo>,
    /// v1.4: the entry record beside the vote log.
    view_entry: Mutex<crate::view_entry::ViewEntryWriter>,
    /// AM35: the block journal an R2 vote's block is made durable in before
    /// the lock is written. `None` only where AM35 is explicitly off (never
    /// on Profile 1) and in tests.
    block_journal: Option<std::sync::Arc<crate::block_journal::BlockJournal>>,
    /// The timeout-count journal, opened on its first write.
    timeout_count: Mutex<Option<File>>,
    /// Set when the member is about to stop: no record that a signature rests on.
    no_records: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The open vote log.
struct LogFile {
    file: File,
    /// The file was replaced and its directory entry is not durable yet.
    dir_unsynced: bool,
}

impl std::fmt::Debug for FileVoteLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileVoteLog")
            .field("path", &self.path)
            .finish()
    }
}

impl FileVoteLog {
    /// Opens (creating if needed) the vote-log file at `path`. Initializes a
    /// new file to 32 zero bytes, conservatively migrates the legacy 8-byte
    /// R1-only format and extends the 16- and 24-byte formats with zero
    /// timeout (E7a) and floor (AM43) fields. Performs one fsync so
    /// initialization/migration is durable before consensus starts.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        Self::open_with_io(path, std::sync::Arc::new(crate::view_entry::OsJournalIo))
    }

    /// [`Self::open`] with the watermark and entry-record writes going
    /// through `io` (tests record the syscall order and inject crashes).
    pub fn open_with_io(
        path: PathBuf,
        io: std::sync::Arc<dyn crate::view_entry::JournalIo>,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.metadata()?.len() {
            0 => {
                file.write_all(&[0u8; VOTE_LOG_BYTES as usize])?;
                file.sync_all()?;
            }
            VOTE_LOG_FIELD_BYTES => {
                let mut prepare = [0u8; 8];
                file.seek(SeekFrom::Start(0))?;
                file.read_exact(&mut prepare)?;
                // Conservative migration: assume the last R1 view may also
                // have reached R2 before the old process crashed.
                file.seek(SeekFrom::Start(VOTE_LOG_FIELD_BYTES))?;
                file.write_all(&prepare)?;
                file.write_all(&[0u8; (VOTE_LOG_BYTES - VOTE_LOG_V2_BYTES) as usize])?;
                file.sync_all()?;
            }
            len @ (VOTE_LOG_V2_BYTES | VOTE_LOG_V3_BYTES) => {
                // A file from before the timeout (E7a) or floor (AM43) field
                // records neither; append the zero fields.
                file.seek(SeekFrom::Start(len))?;
                file.write_all(&vec![0u8; (VOTE_LOG_BYTES - len) as usize])?;
                file.sync_all()?;
            }
            VOTE_LOG_BYTES => {}
            VOTE_LOG_OPEN_BYTES => {
                // A marker: any other last 8 bytes are damage.
                let mut mark = [0u8; 8];
                file.seek(SeekFrom::Start(VOTE_LOG_BYTES))?;
                file.read_exact(&mut mark)?;
                check_vote_log_mark(&path, &mark)?;
            }
            len if len == WAIT_BYTES as u64 => {
                load_wait(&path)?;
            }
            len => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    invalid_vote_log_length(len),
                ));
            }
        }
        // The vote watermark is only crash-safe if a newly created file's
        // directory entry is durable before consensus emits its first vote.
        n42_jmt::snapshot::sync_parent_directory(&path)?;
        let view_entry = Mutex::new(crate::view_entry::ViewEntryWriter::new(&path));
        Ok(Self {
            path,
            file: Mutex::new(LogFile {
                file,
                dir_unsynced: false,
            }),
            io,
            view_entry,
            block_journal: None,
            timeout_count: Mutex::new(None),
            no_records: Default::default(),
        })
    }

    /// Once `no_records` is set, every record that a signature rests on fails
    /// ([`crate::disk_guard`]). The lock and the committed head are still written.
    pub fn with_no_records(
        mut self,
        no_records: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.no_records = no_records;
        self
    }

    fn records_open(&self) -> ConsensusResult<()> {
        if self.no_records.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ConsensusError::VoteLogFsync(
                "the member is stopping for lack of disk space and signs nothing".into(),
            ));
        }
        Ok(())
    }

    /// Makes every R2 vote wait until its block is durable in `journal`
    /// (AM35). See [`VoteLogWriter::ensure_block_durable`].
    pub fn with_block_journal(
        mut self,
        journal: std::sync::Arc<crate::block_journal::BlockJournal>,
    ) -> Self {
        self.block_journal = Some(journal);
        self
    }

    /// Writes the watermark at `offset` and syncs it. Monotonic: under the
    /// file lock the stored value is read first, and a lower `view` is not
    /// written (the stored, higher watermark stays; it is synced again). An
    /// equal value is rewritten, so a repeat retries a record whose earlier
    /// sync failed. `replaceable` is a stored sentinel any value may replace
    /// (the AM43 floor's [`n42_consensus::VOTE_FLOOR_UNKNOWN`]); the sentinel
    /// itself is written only over 0 or the sentinel.
    ///
    /// A record that ends what the marker says replaces the file by one with the
    /// started marker ([`ends_mark`], [`Self::replace`]).
    fn record_at(
        &self,
        offset: u64,
        view: u64,
        abort_point: &str,
        replaceable: Option<u64>,
    ) -> ConsensusResult<()> {
        self.records_open()?;
        let mut guard = self
            .file
            .lock()
            .map_err(|e| ConsensusError::VoteLogFsync(format!("vote log mutex poisoned: {e}")))?;
        use crate::view_entry::JournalFile;
        let log = &mut *guard;
        self.sync_replaced(log).map_err(map_io_err)?;
        if let Some(wait) = read_wait(&mut log.file).map_err(map_io_err)? {
            return self
                .record_while_waiting(log, &wait, offset, view, abort_point)
                .map_err(map_io_err);
        }
        let mut stored = [0u8; 8];
        log.file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| log.file.read_exact(&mut stored))
            .map_err(map_io_err)?;
        let stored = u64::from_le_bytes(stored);
        // The sentinel itself replaces only "no floor" (0) or the sentinel:
        // never a real floor.
        let sentinel_over_value =
            replaceable == Some(view) && stored != 0 && replaceable != Some(stored);
        if !sentinel_over_value && (view >= stored || replaceable == Some(stored)) {
            if ends_mark(&mut log.file, offset, view).map_err(map_io_err)? {
                let mut bytes = read_vote_log(&mut log.file).map_err(map_io_err)?;
                bytes[VOTE_LOG_BYTES as usize..].copy_from_slice(STARTED_MARK);
                let at = offset as usize;
                bytes[at..at + 8].copy_from_slice(&view.to_le_bytes());
                self.replace(log, &bytes).map_err(map_io_err)?;
                crate::qualification_abort_at(abort_point);
                return Ok(());
            }
            self.io
                .write_at(
                    JournalFile::VoteLog,
                    &mut log.file,
                    offset,
                    &view.to_le_bytes(),
                )
                .map_err(map_io_err)?;
        } else {
            tracing::warn!(target: "n42::cl::vote_log", offset, view, stored, "vote log watermark kept: never lowered");
        }
        self.io
            .sync_data(JournalFile::VoteLog, &log.file)
            .map_err(map_io_err)?;
        crate::qualification_abort_at(abort_point);
        Ok(())
    }

    /// The log says that the member waits. A floor ends that, by one rename; nothing else
    /// is recorded.
    fn record_while_waiting(
        &self,
        log: &mut LogFile,
        wait: &WaitRecord,
        offset: u64,
        view: u64,
        abort_point: &str,
    ) -> io::Result<()> {
        let refuse = |what: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, what));
        if offset != VOTE_LOG_FLOOR_OFFSET {
            return refuse(format!(
                "this member waits: view {view} is not recorded and nothing is signed there"
            ));
        }
        if view == n42_consensus::VOTE_FLOOR_UNKNOWN {
            return self.io.sync_data(crate::view_entry::JournalFile::VoteLog, &log.file);
        }
        if wait.least > 1 && view < wait.least {
            return refuse(format!(
                "vote floor {view} lies below {}, the least one of this member",
                wait.least
            ));
        }
        let mut bytes = Vec::with_capacity(VOTE_LOG_OPEN_BYTES as usize);
        for field in [
            wait.last_voted_view,
            wait.last_commit_voted_view,
            wait.last_timeout_view,
            view,
        ] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(STARTED_MARK);
        self.replace(log, &bytes)?;
        crate::qualification_abort_at(abort_point);
        Ok(())
    }

    /// Writes the long form of a member that waits, or changes it. Nothing in it is ever
    /// lowered.
    fn change_wait(&self, change: impl FnOnce(&mut WaitRecord)) -> io::Result<()> {
        let mut log = self
            .file
            .lock()
            .map_err(|e| io::Error::other(format!("vote log mutex poisoned: {e}")))?;
        self.sync_replaced(&mut log)?;
        let found = read_wait(&mut log.file)?;
        let mut wait = match found {
            Some(wait) => wait,
            None => {
                let bytes = read_vote_log(&mut log.file)?;
                let mut mark = [0u8; 8];
                mark.copy_from_slice(&bytes[VOTE_LOG_BYTES as usize..]);
                WaitRecord::after(&bytes, is_new_key(&mark))
            }
        };
        change(&mut wait);
        if found == Some(wait) {
            // It may be from a start that ended before its last sync.
            return self
                .io
                .sync_data(crate::view_entry::JournalFile::VoteLog, &log.file);
        }
        self.replace(&mut log, &wait.encode())?;
        crate::qualification_abort_at("vote_wait_persisted");
        Ok(())
    }

    /// Adds a halt to the note of the first start.
    fn note_halt(&self, what: &str) -> io::Result<()> {
        (self.path.parent()).map_or(Ok(()), |dir| crate::first_start::add_halt(dir, what))
    }

    /// The whole chain starts from one import with one floor: this key votes above the
    /// floor of the wait that this start began, and that wait is over. One write; the
    /// marker of a new key says why there is a floor without a signature.
    pub fn begin_first_start(&self) -> io::Result<u64> {
        let mut log = self
            .file
            .lock()
            .map_err(|e| io::Error::other(format!("vote log mutex poisoned: {e}")))?;
        let wait = read_wait(&mut log.file)?
            .filter(|wait| wait.unproven && wait.own_view == 0 && !wait.barred)
            .filter(|wait| wait.reason != crate::wait_record::WaitReason::Handed)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the vote log is not that of a first start",
                )
            })?;
        let mut bytes = [0, 0, 0, wait.given].map(u64::to_le_bytes).concat();
        bytes.extend_from_slice(STARTED_NEW_KEY_MARK);
        self.replace(&mut log, &bytes)?;
        drop(log);
        crate::qualification_abort_at("first_start_persisted");
        self.keep_floor_beside_loss(wait.given)?;
        Ok(wait.given)
    }

    /// Makes the operator's floor 0 durable, in one write. The floor field cannot hold
    /// it (0 is "no floor"), so a log without a record gets the new-key marker, and an
    /// abstention that knew no view above 1 ends with it. A log that records anything
    /// needs no marker.
    pub fn mark_new_key(&self) -> io::Result<()> {
        if !self.mark(NEW_KEY_MARK)? {
            return self.record_vote_floor(0).map_err(io::Error::other);
        }
        crate::qualification_abort_at("vote_floor_persisted");
        self.keep_floor_beside_loss(0)
    }

    /// A floor that ends an abstention is kept beside the log as well, or an older log
    /// could be put back ([`refuse_older_vote_log`]).
    fn keep_floor_beside_loss(&self, floor: u64) -> io::Result<()> {
        if let Some(loss) = load_vote_record_loss(&self.path)?
            && !matches!(loss, VoteRecordLoss::Floor(known) if known >= floor)
        {
            store_vote_record_loss(&self.path, VoteRecordLoss::Floor(floor))?;
        }
        Ok(())
    }

    /// Writes the journal-open marker durably; a no-op when it is already there. Only
    /// a log that records nothing is marked: the marker is for a start without a
    /// journal. Called before consensus starts, on a start whose journal is missing
    /// and whose plan is [`VoteFloorPlan::None`].
    pub fn mark_journal_open(&self) -> io::Result<()> {
        if self.mark(JOURNAL_OPEN_MARK)? {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "vote log {} records votes; the journal-open marker is only for a start without a journal",
                self.path.display()
            ),
        ))
    }

    /// Puts `mark`, or its started form in a started log, into a log that records
    /// nothing. Returns whether the log carries it now.
    fn mark(&self, mark: &[u8; 8]) -> io::Result<bool> {
        let mut log = self
            .file
            .lock()
            .map_err(|e| io::Error::other(format!("vote log mutex poisoned: {e}")))?;
        self.sync_replaced(&mut log)?;
        let wait = read_wait(&mut log.file)?;
        let mut bytes = read_vote_log(&mut log.file)?;
        if let Some(wait) = &wait {
            bytes[VOTE_LOG_BYTES as usize..].copy_from_slice(STARTED_MARK);
            if wait.least > 1 {
                return Ok(false);
            }
        }
        if mark == NEW_KEY_MARK {
            // Floor 0 takes the place of "no floor known".
            let floor = &mut bytes[VOTE_LOG_FLOOR_OFFSET as usize..VOTE_LOG_BYTES as usize];
            if floor[..] == n42_consensus::VOTE_FLOOR_UNKNOWN.to_le_bytes() {
                floor.fill(0);
            }
        }
        let (fields, found) = bytes.split_at_mut(VOTE_LOG_BYTES as usize);
        let started_form = match mark == JOURNAL_OPEN_MARK {
            true => STARTED_JOURNAL_OPEN_MARK,
            false => STARTED_NEW_KEY_MARK,
        };
        if found[..] == mark[..] || found[..] == started_form[..] {
            return Ok(true);
        }
        if fields.iter().any(|byte| *byte != 0) {
            return Ok(false);
        }
        let started = STARTED_MARKS.iter().any(|started| found[..] == started[..]);
        found.copy_from_slice(if started { started_form } else { mark });
        self.replace(&mut log, &bytes)?;
        Ok(true)
    }

    /// Replaces the log by one with `bytes` ([`replace_vote_log`]) and syncs the
    /// directory. A crash leaves the log as it was or the new one. Later records go to
    /// the new file from the rename on, also when the directory cannot be synced: that
    /// is an error here, and the next record syncs it first.
    fn replace(&self, log: &mut LogFile, bytes: &[u8]) -> io::Result<()> {
        log.file = replace_vote_log(self.io.as_ref(), &self.path, bytes)?;
        log.dir_unsynced = true;
        crate::qualification_abort_at("vote_log_replaced");
        self.sync_replaced(log)
    }

    /// Syncs the directory if the log was replaced and that is not durable yet.
    fn sync_replaced(&self, log: &mut LogFile) -> io::Result<()> {
        if log.dir_unsynced {
            self.io
                .sync_dir(crate::view_entry::JournalFile::VoteLog, &self.path)?;
            log.dir_unsynced = false;
        }
        Ok(())
    }
}

/// The open log's four fields and its marker (zero: none).
fn read_vote_log(file: &mut File) -> io::Result<[u8; VOTE_LOG_OPEN_BYTES as usize]> {
    let mut bytes = [0u8; VOTE_LOG_OPEN_BYTES as usize];
    let len = file.metadata()?.len().min(VOTE_LOG_OPEN_BYTES) as usize;
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut bytes[..len])?;
    Ok(bytes)
}

/// The wait that the open log says, `None` when it says none.
fn read_wait(file: &mut File) -> io::Result<Option<WaitRecord>> {
    if file.metadata()?.len() != WAIT_BYTES as u64 {
        return Ok(None);
    }
    let mut bytes = [0u8; WAIT_BYTES];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut bytes)?;
    WaitRecord::decode(&bytes).map(Some)
}

/// Whether the record of `view` at `offset` ends what the open log's marker says. "No
/// log was found" ends with any record. "This key starts new" ends with the first
/// signature or an abstention; a floor keeps it.
fn ends_mark(file: &mut File, offset: u64, view: u64) -> io::Result<bool> {
    if file.metadata()?.len() != VOTE_LOG_OPEN_BYTES {
        return Ok(false);
    }
    let mut mark = [0u8; 8];
    file.seek(SeekFrom::Start(VOTE_LOG_BYTES))?;
    file.read_exact(&mut mark)?;
    let floor = offset == VOTE_LOG_FLOOR_OFFSET && view != n42_consensus::VOTE_FLOOR_UNKNOWN;
    Ok(&mark == STARTED_NO_LOG_MARK || (is_new_key(&mark) && view != 0 && !floor))
}

impl VoteLogWriter for FileVoteLog {
    fn record_vote(&self, view: u64) -> ConsensusResult<()> {
        self.record_at(0, view, "vote_persisted", None)
    }

    fn signing_closed(&self) -> bool {
        self.no_records.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn block_is_durable(&self, block_hash: B256) -> bool {
        self.block_journal
            .as_ref()
            .is_none_or(|journal| journal.is_durable_or_persisted(block_hash))
    }

    fn block_is_persisted(&self, block_hash: B256) -> bool {
        self.block_journal
            .as_ref()
            .is_some_and(|journal| journal.is_persisted_block(block_hash))
    }

    fn ensure_block_durable(
        &self,
        view: u64,
        block_hash: B256,
    ) -> ConsensusResult<n42_consensus::BlockDurability> {
        let Some(journal) = self.block_journal.as_ref() else {
            return Ok(n42_consensus::BlockDurability::Durable);
        };
        match journal.ensure_durable(block_hash) {
            Ok(crate::block_journal::Durability::Durable(stats)) => {
                if stats.blocks > 0 {
                    tracing::debug!(
                        target: "n42::cl::block_journal",
                        view,
                        %block_hash,
                        blocks = stats.blocks,
                        bytes = stats.bytes,
                        write_us = stats.write_us,
                        fdatasync_us = stats.sync_us,
                        "R2 block made durable"
                    );
                }
                crate::qualification_abort_at("block_journal_synced");
                Ok(n42_consensus::BlockDurability::Durable)
            }
            Ok(crate::block_journal::Durability::Unavailable { missing }) => {
                Ok(n42_consensus::BlockDurability::Unavailable { missing })
            }
            Err(error) => {
                tracing::error!(target: "n42::cl::block_journal", view, %block_hash, %error, "cannot make the R2 block durable; the commit vote is not signed");
                Err(ConsensusError::VoteLogFsync(format!(
                    "block journal for {block_hash}: {error}"
                )))
            }
        }
    }

    fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
        self.record_at(VOTE_LOG_FIELD_BYTES, view, "vote_persisted", None)
    }

    fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
        // A separate abort point: the vote kill tools keep matching votes only.
        self.record_at(VOTE_LOG_TIMEOUT_OFFSET, view, "timeout_persisted", None)
    }

    fn begin_wait(&self, least: u64) -> ConsensusResult<()> {
        self.change_wait(|wait| wait.least = wait.least.max(least))
            .map_err(map_io_err)
    }

    fn raise_least_floor(&self, floor: u64) -> ConsensusResult<()> {
        self.change_wait(|wait| wait.least = wait.least.max(floor))
            .map_err(map_io_err)
    }

    fn collected_floor(&self, floor: u64) -> ConsensusResult<()> {
        self.change_wait(|wait| {
            wait.least = wait.least.max(floor);
            wait.collected = true;
        })
        .map_err(map_io_err)
    }

    fn bar_given_floor(&self) -> ConsensusResult<()> {
        self.change_wait(|wait| wait.barred = true)
            .map_err(map_io_err)
    }

    fn raise_own_view(&self, own: &n42_consensus::OwnViewRecord) -> ConsensusResult<()> {
        self.change_wait(|wait| {
            wait.own_view = wait.own_view.max(own.view);
            wait.count = wait.count.max(own.count);
            if own.signed_elsewhere {
                wait.reason = crate::wait_record::WaitReason::OwnMessage;
                wait.given = wait.given.max(own.view);
            }
        })
        .map_err(|error| {
            // The wait is in memory only.
            if own.signed_elsewhere {
                let what = format!("this key signed elsewhere, view {}: not in the vote log", own.view);
                if let Err(error) = self.note_halt(&what) {
                    tracing::error!(target: "n42::cl::persistence", %error, "{what}, and not in the note");
                }
            }
            map_io_err(error)
        })
    }

    fn end_wait(&self, floor: u64, commit: &QuorumCertificate) -> ConsensusResult<()> {
        let (_, count, _) = own_key_record(&self.path).map_err(map_io_err)?;
        let wait = load_wait(&self.path).map_err(map_io_err)?;
        let state = SignerState {
            floor,
            lock_view: commit.view,
            lock_hash: commit.block_hash,
            base: floor.max(commit.view),
            count,
            collected: wait.is_none_or(|wait| wait.given == 0),
        };
        store_signer_state(&self.path, &state).map_err(map_io_err)?;
        self.record_vote_floor(floor)
    }

    fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
        // The interim "no floor" sentinel is replaced by the floor a view
        // report later sets (V14-1); otherwise the floor only rises.
        self.record_at(
            VOTE_LOG_FLOOR_OFFSET,
            view,
            "vote_floor_persisted",
            Some(n42_consensus::VOTE_FLOOR_UNKNOWN),
        )?;
        if view != n42_consensus::VOTE_FLOOR_UNKNOWN {
            self.keep_floor_beside_loss(view).map_err(map_io_err)?;
        }
        Ok(())
    }

    fn record_timeout_count(&self, view: u64, count: u32) -> ConsensusResult<()> {
        self.records_open()?;
        let mut guard = self.timeout_count.lock().map_err(|e| {
            ConsensusError::VoteLogFsync(format!("timeout-count mutex poisoned: {e}"))
        })?;
        let path = timeout_count_path(&self.path);
        let created = guard.is_none();
        let file = match guard.as_mut() {
            Some(file) => file,
            None => guard.insert(
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .map_err(map_io_err)?,
            ),
        };
        let record = encode_timeout_count(view, count);
        let written = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(&record))
            .and_then(|_| file.set_len(TIMEOUT_COUNT_BYTES as u64))
            .and_then(|_| file.sync_data());
        if let Err(error) = written {
            // Reopen on the next try.
            *guard = None;
            return Err(map_io_err(error));
        }
        if created {
            // A newly created file's directory entry is durable too.
            n42_jmt::snapshot::sync_parent_directory(&path).map_err(|error| {
                *guard = None;
                map_io_err(error)
            })?;
        }
        crate::qualification_abort_at("timeout_count_persisted");
        Ok(())
    }

    fn record_view_entry(&self, cert: &n42_consensus::EntryCertificate) -> ConsensusResult<()> {
        self.records_open()?;
        let mut writer = self
            .view_entry
            .lock()
            .map_err(|e| ConsensusError::VoteLogFsync(format!("view entry mutex poisoned: {e}")))?;
        let started = std::time::Instant::now();
        writer.write(self.io.as_ref(), cert).map_err(map_io_err)?;
        // The write and fdatasync sit on the path of the view's first
        // signature: measured per view.
        let elapsed = started.elapsed();
        metrics::histogram!("n42_view_entry_write_seconds").record(elapsed.as_secs_f64());
        tracing::debug!(
            target: "n42::cl::view_entry",
            kind = cert.kind(),
            write_us = elapsed.as_micros() as u64,
            "view entry record durable"
        );
        crate::qualification_abort_at("view_entry_persisted");
        Ok(())
    }

    fn record_lock(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
        self.record_lock_ext(qc, None)
    }

    fn record_lock_ext(
        &self,
        qc: &QuorumCertificate,
        ext: Option<&n42_consensus::DurableLockExt>,
    ) -> ConsensusResult<()> {
        let bytes = encode_durable_lock(qc, ext)
            .map_err(|e| ConsensusError::VoteLogFsync(format!("encode lock: {e}")))?;

        // The vote-log mutex also serializes lock writers.
        let _guard = self
            .file
            .lock()
            .map_err(|e| ConsensusError::VoteLogFsync(format!("vote log mutex poisoned: {e}")))?;
        let path = durable_lock_path(&self.path);
        // Never down: the higher lock on disk covers the vote or the commit
        // this one is written for, so the caller goes on.
        match load_durable_lock(&self.path) {
            Ok(Some(on_disk)) if on_disk.view > qc.view => {
                tracing::warn!(target: "n42::am35", view = qc.view, on_disk = on_disk.view,
                    "durable lock not lowered: a higher one is on disk");
                return Ok(());
            }
            Ok(Some(on_disk))
                if on_disk.view == qc.view && on_disk.block_hash != qc.block_hash =>
            {
                return Err(ConsensusError::VoteLogFsync(format!(
                    "the durable lock of view {} names block {}, not {}: kept, no vote",
                    qc.view, on_disk.block_hash, qc.block_hash
                )));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(target: "n42::am35", view = qc.view, path = %path.display(), %error,
                    "the durable lock on disk cannot be read any more: replaced by the lock held now");
            }
        }
        write_lock_file(&path, &bytes).map_err(map_io_err)
    }

    fn record_committed_head(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
        // The vote-log mutex serializes it with the other journal writers.
        let _guard = self
            .file
            .lock()
            .map_err(|e| ConsensusError::VoteLogFsync(format!("vote log mutex poisoned: {e}")))?;
        write_committed_head(&self.path, qc).map_err(map_io_err)?;
        crate::qualification_abort_at("committed_head_persisted");
        Ok(())
    }

    fn has_committed_head(&self) -> bool {
        matches!(load_committed_head(&self.path), Ok(Some(_)))
    }

    fn lacks_committed_head(&self, view: u64) -> bool {
        load_committed_head(&self.path).is_ok_and(|marker| marker.is_none_or(|qc| qc.view < view))
    }

    fn committed_head(&self) -> ConsensusResult<Option<QuorumCertificate>> {
        load_committed_head(&self.path).map_err(map_io_err)
    }

    fn record_restore_corruption(&self, view: u64, reason: &str) -> ConsensusResult<()> {
        // The vote-log mutex serializes it with the other journal writers.
        let _guard = self
            .file
            .lock()
            .map_err(|e| ConsensusError::VoteLogFsync(format!("vote log mutex poisoned: {e}")))?;
        let what = format!("restore corruption, certificate of view {view}: {reason}");
        // The next start adds it if this fails.
        if let Err(error) = self.note_halt(&what) {
            tracing::error!(target: "n42::cl::persistence", %error, "the halt is not in the note of the first start");
        }
        write_restore_corruption_marker(&restore_corruption_marker_path(&self.path), view, reason)
            .map_err(map_io_err)
    }
}

/// Writes the committed-head marker beside `vote_log_path`, durable when it returns.
///
/// Monotone across restarts: never moves the marker to a lower or equal view. An
/// unreadable marker is replaced only by a commit (the reader waits on it meanwhile);
/// a start writes only where there is none, and a lock only over one it can read.
pub fn write_committed_head(vote_log_path: &Path, qc: &QuorumCertificate) -> io::Result<()> {
    if let Ok(Some(on_disk)) = load_committed_head(vote_log_path)
        && on_disk.view >= qc.view
    {
        return Ok(());
    }
    let bytes = encode_committed_head(qc).map_err(io::Error::other)?;
    let path = committed_head_path(vote_log_path);
    let tmp_path = path.with_extension("bin.tmp");
    let mut tmp = File::create(&tmp_path)?;
    tmp.write_all(&bytes)?;
    tmp.sync_data()?;
    drop(tmp);
    std::fs::rename(&tmp_path, &path)?;
    n42_jmt::snapshot::sync_parent_directory(&path)
}

/// devlog-283: the committed-head marker C beside `vote_log.bin`. Consensus
/// state like the vote log and `locked_qc.bin`: never restored, deleted or
/// edited by an operator.
pub const COMMITTED_HEAD_FILE: &str = "committed_head.bin";
const COMMITTED_HEAD_MAGIC: &[u8; 4] = b"N42C";

/// The committed-head marker path beside the vote log at `vote_log_path`.
pub fn committed_head_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name(COMMITTED_HEAD_FILE)
}

/// `"N42C" | blake3(payload) | payload`, `payload = bincode(CommitQC)`. The
/// block's height is not stored: a reader takes it from the block's header
/// once the node holds the block, and waits until then.
pub fn encode_committed_head(qc: &QuorumCertificate) -> Result<Vec<u8>, bincode::Error> {
    let payload = bincode::serialize(qc)?;
    let mut bytes = Vec::with_capacity(COMMITTED_HEAD_MAGIC.len() + 32 + payload.len());
    bytes.extend_from_slice(COMMITTED_HEAD_MAGIC);
    bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
    bytes.extend_from_slice(&payload);
    Ok(bytes)
}

/// The committed-head marker's CommitQC, unverified (the reader checks it
/// against its epoch's validator set). `Ok(None)`: no marker. A damaged
/// frame is an error, never a guess.
pub fn load_committed_head(vote_log_path: &Path) -> io::Result<Option<QuorumCertificate>> {
    let path = committed_head_path(vote_log_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("committed-head marker {}: {reason}", path.display()),
        )
    };
    let body = bytes
        .strip_prefix(COMMITTED_HEAD_MAGIC)
        .ok_or_else(|| invalid("bad magic"))?;
    if body.len() < 32 {
        return Err(invalid("truncated"));
    }
    let (checksum, encoded) = body.split_at(32);
    if blake3::hash(encoded).as_bytes() != checksum {
        return Err(invalid("checksum mismatch"));
    }
    let qc: QuorumCertificate =
        bincode::deserialize(encoded).map_err(|e| invalid(&e.to_string()))?;
    Ok(Some(qc))
}

/// AM50 (PR #170 second review, LOW-A): the marker a node writes when a
/// lock or last committed QC it kept unverified at restore FAILS its later
/// check. It sits beside `vote_log.bin`; while it is there the node refuses
/// to start ([`refuse_restore_corruption_marker`]).
pub const RESTORE_CORRUPTION_MARKER_FILE: &str = "am50_restore_corruption.txt";

/// The marker path beside the vote log at `vote_log_path`.
pub fn restore_corruption_marker_path(vote_log_path: &Path) -> PathBuf {
    vote_log_path.with_file_name(RESTORE_CORRUPTION_MARKER_FILE)
}

fn write_restore_corruption_marker(path: &Path, view: u64, reason: &str) -> io::Result<()> {
    let unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let text = format!(
        "AM50 restore corruption\n\
         qc_view: {view}\n\
         written_unix: {unix_secs}\n\
         reason: {reason}\n\
         \n\
         The lock or last committed QC this node restored could not be checked at start and\n\
         FAILED its check later: the consensus state in this data directory is corrupt.\n\
         The node refuses to start while this file is here. To go on, never put\n\
         a backup or copy of consensus files back, whole or in part, but\n\
         {NEW_DIRECTORY_HELP}.\n"
    );
    let mut file = File::create(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    n42_jmt::snapshot::sync_parent_directory(path)
}

/// AM50 (second review LOW-A): refuses the start while the restore
/// corruption marker is beside the vote log at `vote_log_path`. Checked
/// before the engine is built, on every start path. `Err` carries the
/// operator message (what happened, how to clear it).
pub fn refuse_restore_corruption_marker(vote_log_path: &Path) -> Result<(), String> {
    let path = restore_corruption_marker_path(vote_log_path);
    let record = std::fs::read_to_string(&path);
    if !matches!(&record, Err(error) if error.kind() == io::ErrorKind::NotFound)
        && let Some(dir) = path.parent()
        && let Err(error) = crate::first_start::add_halt(dir, "restore corruption: found at a start")
    {
        tracing::error!(target: "n42::cl::persistence", %error, "the halt is not in the note of the first start");
    }
    match record {
        Ok(record) => Err(format!(
            "AM50: {} records that a QC this node kept unverified at restore failed its check (corruption). Never put a backup or copy of consensus files back, whole or in part. To go on, {NEW_DIRECTORY_HELP}. Record (this advice replaces the one in it):\n{record}",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "AM50: the restore corruption marker {} exists but cannot be read ({error}); treat it as present. To go on, {NEW_DIRECTORY_HELP}",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    /// Profile 1: an operator floor is refused beside a snapshot whose vote
    /// log is lost, also after an abstaining start wrote a new log.
    /// Ruling of 2026-12-23: an older vote log put back beside an abstention, or
    /// beside the floor that ended it, does not count as this key's record. The
    /// refusal changes nothing on disk, so it does not heal itself.
    #[test]
    fn an_older_vote_log_put_back_after_a_loss_is_refused_every_time() {
        use n42_consensus::VOTE_FLOOR_UNKNOWN;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let old = dir.path().join("copy");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(40).unwrap();
        log.record_vote(50).unwrap();
        assert_eq!(load_vote_record_loss(&path).unwrap(), None, "nothing was lost yet");
        std::fs::copy(&path, &old).unwrap();
        log.record_vote(60).unwrap();
        refuse_older_vote_log(&path, None).unwrap();

        // The log is lost; the node abstains at view 61. A crash between the two
        // writes leaves an empty log: it abstains again.
        drop(log);
        std::fs::remove_file(&path).unwrap();
        store_vote_record_loss(&path, VoteRecordLoss::Abstaining(61)).unwrap();
        refuse_older_vote_log(&path, None).unwrap();
        let log = FileVoteLog::open(path.clone()).unwrap();
        refuse_older_vote_log(&path, None).unwrap();
        log.record_vote_floor(VOTE_FLOOR_UNKNOWN).unwrap();
        refuse_older_vote_log(&path, None).unwrap();
        assert!(refuse_older_vote_log(&path, Some(61)).is_err());
        refuse_older_vote_log(&path, Some(62)).unwrap();

        let refused_twice = |name: &str| {
            let current = std::fs::read(&path).unwrap();
            std::fs::copy(&old, &path).unwrap();
            let files = || {
                let mut all: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .map(|file| (file.clone(), std::fs::read(file).unwrap()))
                    .collect();
                all.sort();
                all
            };
            let before = files();
            for _ in 0..2 {
                let error = refuse_older_vote_log(&path, None).unwrap_err().to_string();
                assert!(error.contains("older than the loss"), "{name}: {error}");
            }
            assert_eq!(files(), before, "{name}: a refused start changed a file");
            std::fs::write(&path, current).unwrap();
        };
        refused_twice("while it abstains");

        // View reports give it a floor; the older log stays refused.
        log.record_vote_floor(88).unwrap();
        assert_eq!(load_vote_record_loss(&path).unwrap(), Some(VoteRecordLoss::Floor(88)));
        refuse_older_vote_log(&path, None).unwrap();
        log.record_vote(90).unwrap();
        refuse_older_vote_log(&path, None).unwrap();
        refused_twice("after the floor");
        // The log from the time of the abstention abstains, which is safe.
        log.record_vote_floor(70).unwrap();
        assert_eq!(load_vote_record_loss(&path).unwrap(), Some(VoteRecordLoss::Floor(88)));

        // Lost a second time: no operator floor below the one it had.
        drop(log);
        std::fs::remove_file(&path).unwrap();
        assert!(refuse_older_vote_log(&path, Some(80)).is_err());
        refuse_older_vote_log(&path, Some(88)).unwrap();

        std::fs::write(vote_record_loss_path(&path), "N42 vote record lost v1 floor 8").unwrap();
        assert!(refuse_older_vote_log(&path, None).is_err(), "a cut record is damaged");
    }

    /// A new chain's member started once without a floor abstains in view 1; the
    /// operator may then say that the key is new.
    #[test]
    fn a_first_start_that_abstained_may_still_be_told_that_the_key_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        store_vote_record_loss(&path, VoteRecordLoss::Abstaining(1)).unwrap();
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN).unwrap();
        refuse_older_vote_log(&path, Some(0)).unwrap();
        log.record_vote_floor(0).unwrap();
        record_new_key(&path).unwrap();
        refuse_older_vote_log(&path, None).unwrap();
        // A crash before the second place was updated.
        std::fs::write(
            vote_record_loss_path(&path),
            "N42 vote record lost v1 abstaining 1\n",
        )
        .unwrap();
        refuse_older_vote_log(&path, None).unwrap();
    }

    #[test]
    fn a_profile1_start_refuses_a_floor_for_a_lost_vote_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let quiet = genesis_snapshot(40);
        let mut voted = genesis_snapshot(40);
        voted.last_voted_view = 39;
        let mut commit_voted = genesis_snapshot(40);
        commit_voted.last_commit_voted_view = 39;
        let refused = |snapshot: &ConsensusSnapshot| {
            // Without a floor the start is never refused here: it abstains.
            refuse_floor_for_lost_vote_log(&path, None, Some(snapshot)).unwrap();
            refuse_floor_for_lost_vote_log(&path, Some(5000), Some(snapshot)).is_err()
        };
        // A first start: no snapshot, no log.
        refuse_floor_for_lost_vote_log(&path, Some(5000), None).unwrap();
        // The log is absent, or empty.
        for snapshot in [&quiet, &voted, &commit_voted] {
            assert!(refused(snapshot));
        }
        std::fs::write(&path, b"").unwrap();
        for snapshot in [&quiet, &voted, &commit_voted] {
            assert!(refused(snapshot));
        }
        std::fs::remove_file(&path).unwrap();
        // All zero; then what an abstaining start leaves; then its Timeout.
        let log = FileVoteLog::open(path.clone()).unwrap();
        for step in 0..3 {
            match step {
                0 => {}
                1 => log
                    .record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
                    .unwrap(),
                _ => log.record_timeout(41).unwrap(),
            }
            assert!(refused(&voted) && refused(&commit_voted), "{step}");
            // The snapshot's silence proves nothing: the key may have voted after it.
            assert!(refused(&quiet), "{step}");
        }
        let error = refuse_floor_for_lost_vote_log(&path, Some(5000), Some(&voted))
            .unwrap_err()
            .to_string();
        assert!(error.contains("new data directory"), "{error}");
        // Rule 5c: the normal way first, then what to do when it fails.
        for text in [
            "With more than one validator, start here WITHOUT a floor: the node abstains and collects one",
            "If too few answer",
            "above every view that its key may ever have signed in, Timeouts included",
            "one common vote floor above every view that any key signed in or reached",
            "ONE member at a time",
            "lock on disk is above the highest committed view",
            "only if no key ever signed anything on this genesis",
            "nobody can prove that none did, only a new genesis is safe",
            "move it away first",
        ] {
            assert!(error.contains(text), "{text}: {error}");
        }
        // The floor the abstaining start collected is journalled.
        log.record_vote_floor(60).unwrap();
        assert!(!refused(&voted) && !refused(&quiet));
        // The log that belongs to the snapshot.
        for commit in [false, true] {
            let own = dir.path().join(format!("own-{commit}.bin"));
            let log = FileVoteLog::open(own.clone()).unwrap();
            if commit {
                log.record_commit_vote(39).unwrap();
            } else {
                log.record_vote(39).unwrap();
            }
            refuse_floor_for_lost_vote_log(&own, Some(5000), Some(&voted)).unwrap();
        }
    }

    #[test]
    fn a_lost_vote_log_beside_a_snapshot_raises_the_operator_floor() {
        let (missing, floor) = (JournalState::Missing, VoteFloorPlan::Floor);
        assert_eq!(
            raise_floor_to_snapshot(floor(0), missing, Some(40)),
            floor(40)
        );
        assert_eq!(
            raise_floor_to_snapshot(floor(60), missing, Some(40)),
            floor(60)
        );
        // A first start and an abstaining one are unchanged.
        assert_eq!(raise_floor_to_snapshot(floor(0), missing, None), floor(0));
        for plan in [VoteFloorPlan::Abstain, VoteFloorPlan::None] {
            assert_eq!(raise_floor_to_snapshot(plan, missing, Some(40)), plan);
        }
        // A journal that is there holds its own watermarks.
        let present = JournalState::Present(VoteLogRecord {
            last_voted_view: 39,
            ..Default::default()
        });
        assert_eq!(
            raise_floor_to_snapshot(floor(12), present, Some(40)),
            floor(12)
        );
    }

    #[test]
    fn a_cp1_start_refuses_a_floor_below_q_plus_2() {
        let missing = JournalState::Missing;
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(11), missing, Some(10)).is_err());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(0), missing, Some(10)).is_err());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(12), missing, Some(10)).is_ok());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(99), missing, Some(10)).is_ok());
        // Abstaining is always allowed; no CP1 record, no bound.
        assert!(check_cp1_vote_floor(VoteFloorPlan::Abstain, missing, Some(10)).is_ok());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(0), missing, None).is_ok());
        // A journal that only abstained is bound like a missing one.
        let journal = |vote_floor| {
            JournalState::Present(VoteLogRecord {
                last_voted_view: 0,
                last_commit_voted_view: 0,
                last_timeout_view: 9,
                vote_floor,
            })
        };
        // So is a log that only carries the new-key marker.
        let marked = JournalState::Present(VoteLogRecord::default());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(11), marked, Some(10)).is_err());
        let unknown = journal(n42_consensus::VOTE_FLOOR_UNKNOWN);
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(11), unknown, Some(10)).is_err());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(12), unknown, Some(10)).is_ok());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Abstain, unknown, Some(10)).is_ok());
        assert!(check_cp1_vote_floor(VoteFloorPlan::Floor(5), journal(5), Some(10)).is_ok());
        // Saturates at the top.
        assert!(
            check_cp1_vote_floor(VoteFloorPlan::Floor(u64::MAX), missing, Some(u64::MAX)).is_ok()
        );
    }

    /// A start as the node runs it up to the point `killed` names.
    fn floored_start(path: &Path, floor: Option<u64>, killed: Option<&str>) -> io::Result<VoteFloorPlan> {
        let journal = classify_journal(path)?;
        begin_vote_floor_request(path, journal, floor)?;
        if killed == Some("requested") {
            return Ok(VoteFloorPlan::None);
        }
        let log = FileVoteLog::open(path.to_owned())?;
        if killed == Some("opened") {
            return Ok(VoteFloorPlan::None);
        }
        let plan = plan_vote_floor(journal, floor, true);
        match plan {
            VoteFloorPlan::Floor(floor) => {
                log.record_vote_floor(floor).unwrap();
                if floor == 0 {
                    record_new_key(path)?;
                }
                if killed != Some("journalled") {
                    finish_vote_floor_request(path)?;
                }
            }
            VoteFloorPlan::Abstain => {
                log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN).unwrap()
            }
            VoteFloorPlan::None => {}
        }
        Ok(plan)
    }

    /// devlog-294: a floor without a vote record is checked against the stored
    /// header views; with a record, or without a floor, nothing is read.
    #[test]
    fn a_floor_without_a_record_must_be_above_the_stored_views() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let check = |journal, floor, stored: Result<Option<u64>, String>| {
            let stored = stored.map(|block| StoredViews { block, ..Default::default() });
            check_stored_views(&path, journal, floor, true, || stored)
                .map_err(|error| error.to_string())
        };
        let abstained = JournalState::Present(VoteLogRecord {
            last_timeout_view: 3,
            vote_floor: n42_consensus::VOTE_FLOOR_UNKNOWN,
            ..Default::default()
        });
        for journal in [JournalState::Missing, abstained] {
            // Genesis only: the new-chain statement.
            check(journal, Some(0), Ok(None)).unwrap();
            for floor in [0, 39, 40] {
                let error = check(journal, Some(floor), Ok(Some(40))).unwrap_err();
                assert!(error.contains("certificate of view 40"), "{error}");
                assert!(error.contains("least accepted floor is 41"), "{error}");
            }
            check(journal, Some(41), Ok(Some(40))).unwrap();
            // An unreadable header refuses every floor.
            let error = check(journal, Some(1_000), Err("header 7 is missing".into())).unwrap_err();
            assert!(error.contains("header 7 is missing"), "{error}");
        }
        let unread = || panic!("the database is not read");
        for record in [
            VoteLogRecord {
                last_voted_view: 5,
                ..Default::default()
            },
            VoteLogRecord {
                last_timeout_view: 5,
                ..Default::default()
            },
            VoteLogRecord {
                vote_floor: 8,
                ..Default::default()
            },
        ] {
            let journal = JournalState::Present(record);
            check_stored_views(&path, journal, Some(0), true, unread).unwrap();
        }
        check_stored_views(&path, JournalState::Missing, None, true, unread).unwrap();
    }

    /// The view the key entered counts like a stored block, for floor 0 too and
    /// after an abstention too.
    #[test]
    fn a_floor_without_a_record_must_be_above_the_entered_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let abstained = JournalState::Present(VoteLogRecord {
            vote_floor: n42_consensus::VOTE_FLOOR_UNKNOWN,
            ..Default::default()
        });
        for journal in [JournalState::Missing, abstained] {
            let check = |floor, block, entered| {
                let stored = || Ok(StoredViews { block, entered, ..Default::default() });
                check_stored_views(&path, journal, Some(floor), true, stored)
                    .map_err(|error| error.to_string())
            };
            for floor in [0, 1, 12, 16] {
                for block in [None, Some(8)] {
                    let error = check(floor, block, 16).unwrap_err();
                    assert!(error.contains("this key was in view 16"), "{error}");
                    assert!(error.contains("least accepted floor is 17"), "{error}");
                    assert!(error.contains("above every view that this key may ever"), "{error}");
                    assert!(error.contains("beside one every floor is refused"), "{error}");
                    assert!(error.contains("ONE member at a time") && error.contains("only if no key ever signed anything"), "{error}");
                }
            }
            check(17, None, 16).unwrap();
            check(17, Some(8), 16).unwrap();
            assert!(check(17, Some(17), 16).unwrap_err().contains("certificate of view 17"));
            // View 1 counts like any other (5b).
            for floor in [0, 1] {
                let error = check(floor, None, 1).unwrap_err();
                assert!(error.contains("least accepted floor is 2"), "{error}");
            }
            check(2, None, 1).unwrap();
            check(0, None, 0).unwrap();
        }
    }

    /// A log that only says "this key starts new": no vote up to the highest view that was
    /// entered or is stored, and no record at all if that cannot be read.
    #[test]
    fn a_marked_empty_log_is_held_against_the_stored_views() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let new = JournalState::Present(VoteLogRecord::default());
        let start = |floor, abstain_path, stored: Result<StoredViews, String>| {
            let checked = check_stored_views(&path, new, floor, abstain_path, || stored)?;
            let plan = plan_vote_floor(checked.journal, floor, abstain_path);
            io::Result::Ok(checked.hold(plan))
        };
        let views = |block, entered| Ok(StoredViews { block, entered, ..Default::default() });
        // Really new.
        assert_eq!(start(None, true, views(None, 0)).unwrap(), VoteFloorPlan::None);
        assert_eq!(start(Some(0), true, views(None, 0)).unwrap(), VoteFloorPlan::Floor(0));
        // It entered a view.
        for floor in [None, Some(0), Some(12)] {
            assert_eq!(start(floor, true, views(None, 16)).unwrap(), VoteFloorPlan::Floor(16));
        }
        assert_eq!(start(Some(30), true, views(None, 16)).unwrap(), VoteFloorPlan::Floor(30));
        // A block is stored: it was followed.
        for (block, highest) in [(8, 16), (40, 40)] {
            for floor in [None, Some(0), Some(12)] {
                assert_eq!(start(floor, true, views(Some(block), 16)).unwrap(), VoteFloorPlan::Floor(highest));
            }
        }
        // The headers cannot be read.
        let unread = || Err("header 7 is missing".to_owned());
        assert_eq!(start(None, true, unread()).unwrap(), VoteFloorPlan::Abstain);
        assert!(start(Some(0), true, unread()).is_err());
        // A node that cannot abstain holds its votes instead.
        assert_eq!(start(None, false, views(Some(8), 16)).unwrap(), VoteFloorPlan::Floor(16));
        assert!(start(None, false, Err("header 7 is missing".to_owned())).is_err());
    }

    fn marked_log(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("vote_log.bin");
        drop(FileVoteLog::open(path.clone()).unwrap());
        record_new_key(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 40);
        path
    }

    /// The first signature of any kind, or an abstention, leaves a log with the
    /// started marker, and later records are in that file. A floor keeps the marker.
    #[test]
    fn the_first_signature_ends_the_new_key_marker() {
        type Record = fn(&FileVoteLog, u64) -> ConsensusResult<()>;
        let kinds: [(usize, Record); 4] = [
            (0, |log, view| log.record_vote(view)),
            (8, |log, view| log.record_commit_vote(view)),
            (16, |log, view| log.record_timeout(view)),
            (24, |log, view| log.record_vote_floor(view)),
        ];
        for (offset, record) in kinds {
            let dir = tempfile::tempdir().unwrap();
            let path = marked_log(&dir);
            let log = FileVoteLog::open(path.clone()).unwrap();
            // 0 is no record, of any kind.
            log.record_vote_floor(0).unwrap();
            record(&log, 0).unwrap();
            assert!(load_new_key(&path).unwrap());
            let mut expected = [0u8; 40];
            expected[32..].copy_from_slice(match offset {
                24 => b"N42NEWK1",
                _ => b"N42STRT1",
            });
            for view in [5u64, 9] {
                record(&log, view).unwrap();
                expected[offset..offset + 8].copy_from_slice(&view.to_le_bytes());
                assert_eq!(std::fs::read(&path).unwrap(), expected, "offset {offset}");
            }
            // The other fields go to the same new file.
            log.record_timeout(11).unwrap();
            assert_eq!(load_vote_log(&path).unwrap().last_timeout_view, 11);
            assert!(!load_new_key(&path).unwrap());
            assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");
            assert!(!path.with_extension("tmp").exists());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        assert!(!load_new_key(&path).unwrap());
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");
    }

    fn is_started(path: &Path) -> bool {
        let bytes = std::fs::read(path).unwrap();
        bytes.len() == 40 && STARTED_MARKS.iter().any(|mark| bytes[32..] == mark[..])
    }

    /// Whatever a start can find is marked with its fields kept, and every rule reads
    /// it as before: journal, floor plan, loss, lost log, markers.
    #[test]
    fn a_started_log_is_read_as_before() {
        const UNKNOWN: u64 = n42_consensus::VOTE_FLOOR_UNKNOWN;
        let log = |fields: [u64; 4], mark: &[u8]| {
            let mut bytes = fields.map(u64::to_le_bytes).concat();
            bytes.extend_from_slice(mark);
            Some(bytes)
        };
        let logs = [
            (None, b"N42STRL1"),
            (Some(Vec::new()), b"N42STRL1"),
            (log([0, 0, 0, 0], b""), b"N42STRL1"),
            (log([5, 4, 7, 0], b""), b"N42STRT1"),
            (log([0, 0, 0, 12], b""), b"N42STRT1"),
            (log([5, 4, 7, 12], b""), b"N42STRT1"),
            (log([0, 0, 0, UNKNOWN], b""), b"N42STRT1"),
            (log([0, 0, 7, UNKNOWN], b""), b"N42STRT1"),
            (log([0, 0, 0, 0], b"N42OPEN1"), b"N42STRO1"),
            (log([5, 4, 7, 12], b"N42OPEN1"), b"N42STRO1"),
            (log([0, 0, 0, 0], b"N42NEWK1"), b"N42STRN1"),
        ];
        let quiet = genesis_snapshot(40);
        let mut voted = genesis_snapshot(40);
        voted.last_voted_view = 39;
        let losses = [
            None,
            Some(VoteRecordLoss::Abstaining(1)),
            Some(VoteRecordLoss::Abstaining(9)),
            Some(VoteRecordLoss::Floor(12)),
        ];
        for (found, mark) in &logs {
            for loss in losses {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("vote_log.bin");
                if let Some(bytes) = found {
                    std::fs::write(&path, bytes).unwrap();
                }
                if let Some(loss) = loss {
                    store_vote_record_loss(&path, loss).unwrap();
                }
                let read = || {
                    let journal = classify_journal(&path).unwrap();
                    let floors = [None, Some(0), Some(6), Some(13)];
                    (
                        journal,
                        floors.map(|floor| plan_vote_floor(journal, floor, true)),
                        floors.map(|floor| refuse_older_vote_log(&path, floor).is_ok()),
                        [None, Some(&quiet), Some(&voted)].map(|snapshot| {
                            (
                                refuse_votes_without_snapshot(&path, snapshot).is_ok(),
                                floors.map(|floor| {
                                    refuse_floor_for_lost_vote_log(&path, floor, snapshot).is_ok()
                                }),
                            )
                        }),
                        refuse_cut_vote_log(&path).is_ok(),
                        refuse_missing_lock_file(&path).is_ok(),
                        floors.map(|floor| {
                            let asked = begin_vote_floor_request(&path, journal, floor).is_ok();
                            finish_vote_floor_request(&path).unwrap();
                            let stored = || {
                                Ok(StoredViews {
                                    block: Some(10),
                                    ..Default::default()
                                })
                            };
                            let start = check_stored_views(&path, journal, floor, true, stored);
                            (asked, start.ok())
                        }),
                        (
                            load_new_key(&path).unwrap(),
                            load_journal_open(&path).unwrap(),
                        ),
                    )
                };
                let before = read();
                record_started(&path).unwrap();
                let bytes = std::fs::read(&path).unwrap();
                let mut kept = found.clone().unwrap_or_default();
                kept.resize(32, 0);
                assert_eq!(&bytes[..32], &kept[..32]);
                assert_eq!(&bytes[32..], &mark[..]);
                assert!(is_started(&path));
                assert_eq!(read(), before, "{found:?} {loss:?}");
                assert!(!path.with_extension("tmp").exists());
                // The second start changes nothing, and no record takes the marker away.
                record_started(&path).unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                let log = FileVoteLog::open(path.clone()).unwrap();
                for floor in [0, 21] {
                    log.record_vote_floor(floor).unwrap();
                    assert!(is_started(&path));
                }
                log.record_vote(22).unwrap();
                log.record_commit_vote(23).unwrap();
                log.record_timeout(24).unwrap();
                assert!(is_started(&path));
                let record = VoteLogRecord {
                    last_voted_view: 22,
                    last_commit_voted_view: 23,
                    last_timeout_view: 24,
                    vote_floor: 21,
                };
                assert_eq!(load_vote_log(&path).unwrap(), record);
            }
        }
    }

    /// A start that signs nothing left 32 zero bytes, and a snapshot without votes is
    /// beside them: a lost record, at every start. No floor is accepted and the start
    /// abstains, until it has collected a floor. An older marker says what the zeros are.
    #[test]
    fn an_all_zero_log_beside_a_snapshot_is_lost_at_every_start() {
        let snapshot = genesis_snapshot(40);
        for own_marker in [None, Some(NEW_KEY_MARK), Some(JOURNAL_OPEN_MARK)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            let mut zero = vec![0u8; 32];
            zero.extend_from_slice(own_marker.map_or(&[][..], |mark| &mark[..]));
            std::fs::write(&path, &zero).unwrap();
            for start in 0..3 {
                refuse_floor_for_lost_vote_log(&path, None, Some(&snapshot)).unwrap();
                for floor in [0, 41, 5000] {
                    let refused =
                        refuse_floor_for_lost_vote_log(&path, Some(floor), Some(&snapshot));
                    assert_eq!(refused.is_err(), own_marker.is_none(), "{start} {floor}");
                }
                if own_marker.is_none() {
                    let journal = classify_journal(&path).unwrap();
                    let journal = journal_beside_snapshot(journal, Some(&snapshot));
                    assert_eq!(journal, JournalState::Missing);
                    let plan = plan_vote_floor(journal, None, true);
                    assert_eq!(plan, VoteFloorPlan::Abstain);
                }
                record_started(&path).unwrap();
                if own_marker.is_none() {
                    assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRL1");
                }
            }
            if own_marker.is_some() {
                continue;
            }
            let log = FileVoteLog::open(path.clone()).unwrap();
            let refused =
                || refuse_floor_for_lost_vote_log(&path, Some(5000), Some(&snapshot)).is_err();
            log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
                .unwrap();
            assert!(refused());
            log.record_vote_floor(60).unwrap();
            assert!(!refused());
        }
    }

    /// Floor 0 in a new directory, stopped between its record and the new-key marker: the
    /// next start abstains without the flag, and takes it again.
    #[test]
    fn a_stop_before_the_new_key_marker_leaves_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        record_started(&path).unwrap();
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(0).unwrap();
        drop(log);
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");
        record_started(&path).unwrap();
        let journal = classify_journal(&path).unwrap();
        assert_eq!(journal, JournalState::Missing);
        assert_eq!(plan_vote_floor(journal, None, true), VoteFloorPlan::Abstain);
        assert_eq!(
            plan_vote_floor(journal, Some(0), true),
            VoteFloorPlan::Floor(0)
        );
        record_new_key(&path).unwrap();
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRN1");
        assert_ne!(classify_journal(&path).unwrap(), JournalState::Missing);
    }

    /// The new-key marker beside a floor changes no rule: the floor is the record.
    #[test]
    fn the_new_key_marker_beside_a_floor_says_nothing() {
        let mut voted = genesis_snapshot(40);
        voted.last_voted_view = 39;
        let losses = [
            None,
            Some(VoteRecordLoss::Abstaining(9)),
            Some(VoteRecordLoss::Floor(12)),
            Some(VoteRecordLoss::Floor(30)),
        ];
        for loss in losses {
            let read = |mark: &[u8]| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("vote_log.bin");
                let mut bytes = [0u64, 0, 0, 21].map(u64::to_le_bytes).concat();
                bytes.extend_from_slice(mark);
                std::fs::write(&path, bytes).unwrap();
                if let Some(loss) = loss {
                    store_vote_record_loss(&path, loss).unwrap();
                }
                let journal = classify_journal(&path).unwrap();
                [None, Some(0), Some(25), Some(40)].map(|floor| {
                    let stored = || {
                        Ok(StoredViews {
                            block: Some(30),
                            ..Default::default()
                        })
                    };
                    (
                        journal_beside_snapshot(journal, Some(&voted)),
                        plan_vote_floor(journal, floor, true),
                        refuse_older_vote_log(&path, floor).is_ok(),
                        refuse_floor_for_lost_vote_log(&path, floor, Some(&voted)).is_ok(),
                        check_stored_views(&path, journal, floor, true, stored).ok(),
                    )
                })
            };
            // But for the blocks that were followed: nothing is voted up to them.
            let marked = read(STARTED_NEW_KEY_MARK);
            let held = marked.map(|start| start.4.map(|checked| checked.hold_through));
            assert_eq!(held, [Some(30); 4]);
            let plain = read(STARTED_MARK).map(|mut start| {
                start.4 = start.4.map(|checked| CheckedStart {
                    hold_through: 30,
                    ..checked
                });
                start
            });
            assert_eq!(marked, plain, "{loss:?}");
        }
    }

    /// A missing, 0-byte or all-zero log beside a lock file, and one of 1 to 31 bytes beside
    /// anything: a member's start is refused before the marker, with and without a floor or
    /// a snapshot, and writes nothing. The checks are those of the start, in its order.
    #[test]
    fn a_log_without_a_record_beside_a_lock_is_refused_and_nothing_is_written() {
        let snapshot = genesis_snapshot(40);
        let start = |path: &Path, floor, snapshot: Option<&ConsensusSnapshot>| {
            refuse_restore_corruption_marker(path).map_err(io::Error::other)?;
            refuse_cut_vote_log(path)?;
            classify_journal(path)?;
            refuse_votes_without_snapshot(path, snapshot)?;
            refuse_missing_lock_file(path).map_err(io::Error::other)?;
            refuse_older_vote_log(path, floor)?;
            refuse_floor_for_lost_vote_log(path, floor, snapshot)?;
            record_started(path)
        };
        let logs = (0..=32).map(Some).chain([None]);
        for (log, locked) in logs.flat_map(|log| [(log, true), (log, false)]) {
            for floor in [None, Some(0), Some(5000)] {
                for snapshot in [None, Some(&snapshot)] {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("vote_log.bin");
                    if locked {
                        let other = dir.path().join("other.bin");
                        let log = FileVoteLog::open(other.clone()).unwrap();
                        log.record_lock(&lock_at(4)).unwrap();
                        drop(log);
                        std::fs::remove_file(other).unwrap();
                    }
                    if let Some(len) = log {
                        std::fs::write(&path, vec![0u8; len]).unwrap();
                    }
                    let files = || -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
                        (std::fs::read_dir(dir.path()).unwrap())
                            .map(|entry| entry.unwrap().path())
                            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
                            .collect()
                    };
                    let before = files();
                    let refused = start(&path, floor, snapshot).is_err();
                    let at = format!("{log:?} {locked} {floor:?} {}", snapshot.is_some());
                    let lost = floor.is_some() && snapshot.is_some();
                    let cut = log.is_some_and(|len| (1..32).contains(&len));
                    assert_eq!(refused, locked || lost || cut, "{at}");
                    assert_eq!(files() == before, refused, "{at}");
                }
            }
        }
    }

    /// A vote log that is a symbolic link is not replaced.
    #[test]
    fn a_link_in_the_place_of_the_log_is_not_marked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let elsewhere = dir.path().join("elsewhere.bin");
        let old = 5u64.to_le_bytes().repeat(4);
        std::fs::write(&elsewhere, &old).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let error = record_started(&path).unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
        assert_eq!(std::fs::read(&elsewhere).unwrap(), old);
        assert!(path.is_symlink());
    }

    /// A start in an empty directory that ended before it had a floor leaves a lost
    /// log behind, not one that a floor is accepted for. Its floor ends that.
    #[test]
    fn a_log_made_by_a_start_that_got_no_further_is_still_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let snapshot = genesis_snapshot(40);
        let refused =
            || refuse_floor_for_lost_vote_log(&path, Some(5000), Some(&snapshot)).is_err();
        assert!(refused());
        for _ in 0..2 {
            record_started(&path).unwrap();
            drop(FileVoteLog::open(path.clone()).unwrap());
            assert!(refused());
        }
        FileVoteLog::open(path.clone())
            .unwrap()
            .record_vote_floor(0)
            .unwrap();
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");
        assert!(!refused());
    }

    /// The two older markers written after the start's: same meaning, and the log stays
    /// a started one.
    #[test]
    fn the_older_markers_have_a_started_form() {
        type Mark = fn(&FileVoteLog) -> io::Result<()>;
        type Marked = fn(&Path) -> io::Result<bool>;
        let markers: [(Mark, Marked, &[u8]); 2] = [
            (FileVoteLog::mark_new_key, load_new_key, b"N42STRN1"),
            (
                FileVoteLog::mark_journal_open,
                load_journal_open,
                b"N42STRO1",
            ),
        ];
        for (mark, marked, bytes) in markers {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            record_started(&path).unwrap();
            assert!(!marked(&path).unwrap());
            let log = FileVoteLog::open(path.clone()).unwrap();
            for _ in 0..2 {
                mark(&log).unwrap();
                record_started(&path).unwrap();
                assert!(marked(&path).unwrap());
                assert_eq!(&std::fs::read(&path).unwrap()[32..], bytes);
            }
            // A floor keeps it, and goes to the file that has the marker now.
            log.record_vote_floor(9).unwrap();
            assert!(marked(&path).unwrap());
            assert_eq!(load_vote_log(&path).unwrap().vote_floor, 9);
        }
        // A lock beside an all-zero started log is as partial as without the marker.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        record_started(&path).unwrap();
        FileVoteLog::open(path.clone())
            .unwrap()
            .record_lock(&lock_at(4))
            .unwrap();
        let error = classify_journal(&path).unwrap_err().to_string();
        assert!(error.contains("partial (AM43)"), "{error}");
    }

    /// A cut at each step of every write that replaces the log, in the order of the
    /// calls. Nothing is renamed before it is synced, and nothing is reported as done
    /// before the directory is synced. Up to the rename the old log is there, after it
    /// either may be; the next start goes on from both, whatever the temporary file is.
    #[test]
    fn a_cut_at_any_step_leaves_the_old_log_or_the_new_one() {
        use crate::view_entry::{JournalFile, JournalOp, OsJournalIo, RecordingIo};
        type Step = fn(&Path, std::sync::Arc<RecordingIo>) -> io::Result<()>;
        fn log(path: &Path, io: std::sync::Arc<RecordingIo>) -> FileVoteLog {
            FileVoteLog::open_with_io(path.to_owned(), io).unwrap()
        }
        let new_key = |mark: &[u8]| [&[0u8; 32][..], mark].concat();
        let record = [5u64, 4, 7, 12].map(u64::to_le_bytes).concat();
        let steps: [(&str, Option<Vec<u8>>, Step); 5] = [
            ("start, no log", None, |path, io| {
                record_started_with_io(path, io.as_ref())
            }),
            ("start, record", Some(record), |path, io| {
                record_started_with_io(path, io.as_ref())
            }),
            ("new key", Some(new_key(b"N42STRT1")), |path, io| {
                log(path, io).mark_new_key()
            }),
            ("journal open", Some(new_key(b"N42STRT1")), |path, io| {
                log(path, io).mark_journal_open()
            }),
            ("first signature", Some(new_key(b"N42STRN1")), |path, io| {
                log(path, io).record_vote(9).map_err(io::Error::other)
            }),
        ];
        for (name, old, step) in steps {
            let found = |dir: &tempfile::TempDir| {
                let path = dir.path().join("vote_log.bin");
                if let Some(bytes) = &old {
                    std::fs::write(&path, bytes).unwrap();
                }
                path
            };
            let dir = tempfile::tempdir().unwrap();
            let path = found(&dir);
            let io = std::sync::Arc::new(RecordingIo::new());
            step(&path, io.clone()).unwrap();
            let new = std::fs::read(&path).unwrap();
            assert_eq!(
                io.ops(),
                [
                    JournalOp::Write {
                        file: JournalFile::NewVoteLog,
                        offset: 0,
                        bytes: new.clone(),
                    },
                    JournalOp::SyncData(JournalFile::NewVoteLog),
                    JournalOp::Rename(JournalFile::VoteLog),
                    JournalOp::SyncDir(JournalFile::VoteLog),
                ],
                "{name}"
            );

            // Before the write, the fsync, the rename and the directory sync.
            for done in 0..4 {
                let dir = tempfile::tempdir().unwrap();
                let path = found(&dir);
                let tmp = path.with_extension("tmp");
                let io = std::sync::Arc::new(RecordingIo::crashing_after(done, true));
                assert!(step(&path, io.clone()).is_err(), "{name} {done}");
                assert_eq!(io.ops().len(), done);
                let on_disk = std::fs::read(&path).ok();
                let expected = match done {
                    3 => Some(new.clone()),
                    _ => old.clone(),
                };
                assert_eq!(on_disk, expected, "{name} {done}");
                assert_eq!(tmp.exists(), done < 3);

                // Unsynced, the temporary file may hold anything; the rename may be lost.
                let left = [
                    None,
                    Some(Vec::new()),
                    Some(new[..20].to_vec()),
                    Some(vec![0; 40]),
                ];
                for log in [old.clone(), on_disk] {
                    for left in &left {
                        for (path, bytes) in [(&path, &log), (&tmp, left)] {
                            let _ = std::fs::remove_file(path);
                            if let Some(bytes) = bytes {
                                std::fs::write(path, bytes).unwrap();
                            }
                        }
                        let before = classify_journal(&path).unwrap();
                        record_started_with_io(&path, &OsJournalIo).unwrap();
                        assert_eq!(classify_journal(&path).unwrap(), before, "{name} {done}");
                        assert!(is_started(&path));
                        step(&path, std::sync::Arc::new(RecordingIo::new())).unwrap();
                        let read = |bytes: &[u8]| {
                            let copy = dir.path().join("copy.bin");
                            std::fs::write(&copy, bytes).unwrap();
                            load_vote_log(&copy).unwrap()
                        };
                        assert_eq!(load_vote_log(&path).unwrap(), read(&new), "{name} {done}");
                    }
                }
            }
        }
    }

    /// A marker that cannot be written is an error and leaves the log as it was; so
    /// does a crash before the rename. A damaged log is never marked over.
    #[test]
    fn a_failed_started_marker_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let tmp = path.with_extension("tmp");
        let old = 5u64.to_le_bytes().repeat(4);
        std::fs::write(&path, &old).unwrap();
        std::fs::create_dir(&tmp).unwrap();
        assert!(record_started(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old);
        std::fs::remove_dir(&tmp).unwrap();
        std::fs::write(&tmp, [7u8; 50]).unwrap();
        let before = classify_journal(&path).unwrap();
        record_started(&path).unwrap();
        assert_eq!(classify_journal(&path).unwrap(), before);
        assert!(!tmp.exists());

        let mut unknown = std::fs::read(&path).unwrap();
        assert_eq!(unknown.len(), 40);
        unknown[39] ^= 1;
        for damaged in [&unknown[..], &unknown[..36], &unknown[..5]] {
            std::fs::write(&path, damaged).unwrap();
            assert!(record_started(&path).is_err(), "{} bytes", damaged.len());
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
        }
    }

    /// The replacement cannot be written: the vote is not recorded, the marked
    /// empty log stays, and a later try succeeds. A crash there leaves the same.
    #[test]
    fn a_failed_or_interrupted_replacement_keeps_the_marked_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        let marked = std::fs::read(&path).unwrap();
        let tmp = path.with_extension("tmp");
        let log = FileVoteLog::open(path.clone()).unwrap();
        std::fs::create_dir(&tmp).unwrap();
        assert!(log.record_vote(5).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), marked);
        std::fs::remove_dir(&tmp).unwrap();
        drop(log);

        // Killed after the temporary file, before the rename.
        std::fs::write(&tmp, [7u8; 20]).unwrap();
        let new = JournalState::Present(VoteLogRecord::default());
        assert_eq!(classify_journal(&path).unwrap(), new);
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote(5).unwrap();
        assert!(!tmp.exists());
        assert_eq!(load_vote_log(&path).unwrap().last_voted_view, 5);
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");
    }

    /// The directory sync after the rename fails: the vote is refused, the next
    /// record syncs the directory first, and it goes to the new file.
    #[test]
    fn an_unsynced_replacement_is_synced_before_the_next_record() {
        #[derive(Debug, Default)]
        struct FailingDir {
            broken: std::sync::atomic::AtomicBool,
            synced: std::sync::atomic::AtomicUsize,
        }
        use std::sync::atomic::Ordering::SeqCst;
        impl crate::view_entry::JournalIo for FailingDir {
            fn sync_dir(&self, _: crate::view_entry::JournalFile, _: &Path) -> io::Result<()> {
                if self.broken.load(SeqCst) {
                    return Err(io::Error::other("directory"));
                }
                self.synced.fetch_add(1, SeqCst);
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        let io = std::sync::Arc::new(FailingDir::default());
        let log = FileVoteLog::open_with_io(path.clone(), io.clone()).unwrap();
        io.broken.store(true, SeqCst);
        assert!(log.record_vote(5).is_err());
        assert!(log.record_vote(5).is_err());
        io.broken.store(false, SeqCst);
        log.record_vote(6).unwrap();
        assert_eq!(io.synced.load(SeqCst), 1);
        log.record_vote(7).unwrap();
        assert_eq!(io.synced.load(SeqCst), 1, "once");
        assert_eq!(load_vote_log(&path).unwrap().last_voted_view, 7);
        assert_eq!(&std::fs::read(&path).unwrap()[32..], b"N42STRT1");

        // A marker that is there already is not reported as done either.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        record_started(&path).unwrap();
        let log = FileVoteLog::open_with_io(path.clone(), io.clone()).unwrap();
        io.broken.store(true, SeqCst);
        assert!(log.mark_new_key().is_err());
        assert!(load_new_key(&path).unwrap());
        assert!(log.mark_new_key().is_err());
        io.broken.store(false, SeqCst);
        log.mark_new_key().unwrap();
        assert_eq!(io.synced.load(SeqCst), 2);
    }

    /// The last start may have ended before its last sync: the next one syncs the marked
    /// log and its directory again, and ends if it cannot.
    #[test]
    fn a_marked_log_is_synced_again_at_the_next_start() {
        use crate::view_entry::{JournalFile, JournalOp, RecordingIo};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        record_started(&path).unwrap();
        let io = RecordingIo::new();
        record_started_with_io(&path, &io).unwrap();
        assert_eq!(
            io.ops(),
            [
                JournalOp::SyncData(JournalFile::VoteLog),
                JournalOp::SyncDir(JournalFile::VoteLog),
            ]
        );
        for done in 0..2 {
            let io = RecordingIo::crashing_after(done, false);
            assert!(record_started_with_io(&path, &io).is_err(), "{done}");
        }
    }

    /// A marker cut off by a crash is refused, and the error says what to do.
    #[test]
    fn a_torn_marker_is_refused_with_a_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        for len in [33, 39, 40] {
            std::fs::write(&path, vec![0u8; len]).unwrap();
            for error in [
                classify_journal(&path).unwrap_err(),
                FileVoteLog::open(path.clone()).unwrap_err(),
            ] {
                for text in [
                    "remove the vote log",
                    "On Profile 1 with more than one validator, and only if there is no locked_qc.bin",
                    "In every other case: Do not delete or move locked_qc.bin",
                    "ONE member at a time",
                ] {
                    assert!(error.to_string().contains(text), "{text}: {error}");
                }
            }
        }
        // A damaged marker over real votes. Moving the log away is no record, so the
        // start abstains; beside a durable lock it is refused.
        let mut voted = 5u64.to_le_bytes().repeat(4);
        voted.extend(b"N42OPENx");
        std::fs::write(&path, voted).unwrap();
        assert!(classify_journal(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        let journal = classify_journal(&path).unwrap();
        assert_eq!(plan_vote_floor(journal, None, true), VoteFloorPlan::Abstain);
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock(&lock_at(4)).unwrap();
        drop(log);
        std::fs::remove_file(&path).unwrap();
        let error = classify_journal(&path).unwrap_err().to_string();
        assert!(error.contains("partial (AM43)"), "{error}");
        std::fs::write(&path, [0u8; 41]).unwrap();
        let error = classify_journal(&path).unwrap_err().to_string();
        assert!(!error.contains("remove the vote log"), "{error}");
    }

    /// The lock on disk never goes down; the caller is not refused. A record of
    /// the same view is rewritten, an unreadable one replaced.
    #[test]
    fn the_durable_lock_is_never_lowered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        let on_disk = || load_durable_lock_record(&path).unwrap().unwrap();
        log.record_lock(&lock_at(9)).unwrap();
        log.record_lock(&lock_at(4)).unwrap();
        assert_eq!(on_disk().0, lock_at(9));
        let ext = n42_consensus::DurableLockExt::default();
        log.record_lock_ext(&lock_at(9), Some(&ext)).unwrap();
        let rewritten = n42_consensus::RestoredLockExt::Present(ext);
        assert_eq!(on_disk(), (lock_at(9), rewritten));
        log.record_lock(&lock_at(10)).unwrap();
        assert_eq!(on_disk().0, lock_at(10));
        std::fs::write(durable_lock_path(&path), b"torn").unwrap();
        log.record_lock(&lock_at(4)).unwrap();
        assert_eq!(on_disk().0, lock_at(4));
    }

    /// Floor 0 is a statement that survives a restart before the first
    /// signature, also over an earlier abstention. A log without it (absent,
    /// empty, all zero) is still no record.
    #[test]
    fn a_new_key_statement_survives_a_restart() {
        for abstained in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            if abstained {
                assert_eq!(floored_start(&path, None, None).unwrap(), VoteFloorPlan::Abstain);
            }
            assert_eq!(floored_start(&path, Some(0), None).unwrap(), VoteFloorPlan::Floor(0));
            let new = JournalState::Present(VoteLogRecord::default());
            assert_eq!(classify_journal(&path).unwrap(), new);
            assert!(load_new_key(&path).unwrap() && !load_journal_open(&path).unwrap());
            // Again with and without the flag: nothing changes.
            for floor in [None, Some(0), None] {
                let plan = floored_start(&path, floor, None).unwrap();
                assert!(matches!(plan, VoteFloorPlan::None | VoteFloorPlan::Floor(0)));
                assert_eq!(classify_journal(&path).unwrap(), new);
            }
            // A lock taken before the first vote does not make it partial.
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_lock(&lock_at(4)).unwrap();
            assert_eq!(classify_journal(&path).unwrap(), new);
            // The log is a normal one from here on.
            log.record_vote(5).unwrap();
            drop(log);
            let voted = JournalState::Present(VoteLogRecord {
                last_voted_view: 5,
                ..Default::default()
            });
            assert_eq!(classify_journal(&path).unwrap(), voted);
            assert_eq!(plan_vote_floor(voted, None, true), VoteFloorPlan::None);

            // Lost, empty or all zero without the marker: no record.
            std::fs::remove_file(durable_lock_path(&path)).unwrap();
            for lost in [&[0u8; 32][..], &[]] {
                std::fs::write(&path, lost).unwrap();
                assert_eq!(classify_journal(&path).unwrap(), JournalState::Missing);
            }
            std::fs::remove_file(&path).unwrap();
            assert_eq!(floored_start(&path, None, None).unwrap(), VoteFloorPlan::Abstain);
        }
    }

    /// The marker is written only into a log that records nothing.
    #[test]
    fn a_log_with_a_record_is_not_marked_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_timeout(3).unwrap();
        let before = std::fs::read(&path).unwrap();
        record_new_key(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// An all-zero marked log beside a snapshot that records votes is not this
    /// key's log (an old copy put back).
    #[test]
    fn a_new_key_statement_does_not_outweigh_a_snapshot_with_votes() {
        let new = JournalState::Present(VoteLogRecord::default());
        let mut snapshot = genesis_snapshot(4);
        assert_eq!(journal_beside_snapshot(new, None), new);
        assert_eq!(journal_beside_snapshot(new, Some(&snapshot)), new);
        snapshot.last_voted_view = 3;
        assert_eq!(journal_beside_snapshot(new, Some(&snapshot)), JournalState::Missing);
        let signed = JournalState::Present(VoteLogRecord {
            last_timeout_view: 3,
            ..Default::default()
        });
        assert_eq!(journal_beside_snapshot(signed, Some(&snapshot)), signed);
    }

    /// A refused floor leaves no request in the way of an abstaining start; a
    /// node that would vote without a floor keeps it.
    #[test]
    fn a_floor_refused_for_the_stored_views_leaves_the_abstaining_start_open() {
        for abstain_path in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            floored_start(&path, Some(30), Some("opened")).unwrap();
            let journal = classify_journal(&path).unwrap();
            assert_eq!(journal, JournalState::Missing);
            let stored = || Ok(StoredViews { block: Some(40), ..Default::default() });
            check_stored_views(&path, journal, Some(30), abstain_path, stored)
                .unwrap_err();
            let next = floored_start(&path, None, None);
            match abstain_path {
                true => assert_eq!(next.unwrap(), VoteFloorPlan::Abstain),
                false => assert!(next.is_err()),
            }
        }
    }

    #[test]
    fn a_floor_a_killed_start_never_journalled_is_not_left_behind() {
        for first in [true, false] {
            for killed in ["requested", "opened"] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("vote_log.bin");
                if !first {
                    floored_start(&path, Some(5_000), None).unwrap();
                }
                floored_start(&path, Some(9_000), Some(killed)).unwrap();
                let before = std::fs::read(&path).ok();
                for lower in [None, Some(0), Some(5_000), Some(8_999)] {
                    let error = floored_start(&path, lower, None).unwrap_err().to_string();
                    assert!(error.contains("vote floor 9000"), "{error}");
                }
                assert_eq!(std::fs::read(&path).ok(), before, "a refused start changes nothing");
                assert_eq!(
                    floored_start(&path, Some(9_000), None).unwrap(),
                    VoteFloorPlan::Floor(9_000)
                );
                assert!(!vote_floor_request_path(&path).exists());
                assert_eq!(
                    floored_start(&path, None, None).unwrap(),
                    VoteFloorPlan::Floor(9_000)
                );
            }
        }
    }

    #[test]
    fn a_floor_already_journalled_ends_its_request_and_needs_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        floored_start(&path, Some(1_000), Some("journalled")).unwrap();
        assert_eq!(load_vote_floor_request(&path).unwrap(), Some(1_000));
        assert_eq!(floored_start(&path, None, None).unwrap(), VoteFloorPlan::Floor(1_000));
        assert_eq!(load_vote_floor_request(&path).unwrap(), None);
        // A lower or equal floor asks for nothing new.
        begin_vote_floor_request(&path, classify_journal(&path).unwrap(), Some(1_000)).unwrap();
        begin_vote_floor_request(&path, classify_journal(&path).unwrap(), Some(7)).unwrap();
        assert!(!vote_floor_request_path(&path).exists());
    }

    /// The abstaining sentinel is no floor, though it is the largest value.
    #[test]
    fn an_abstaining_journal_does_not_satisfy_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(floored_start(&path, None, None).unwrap(), VoteFloorPlan::Abstain);
        floored_start(&path, Some(50), Some("opened")).unwrap();
        assert!(floored_start(&path, None, None).is_err());
        assert_eq!(floored_start(&path, Some(60), None).unwrap(), VoteFloorPlan::Floor(60));
    }

    #[test]
    fn the_abstaining_sentinel_is_no_operator_floor() {
        assert!(refuse_sentinel_floor(Some(u64::MAX)).is_err());
        for floor in [None, Some(0), Some(u64::MAX - 1)] {
            assert_eq!(refuse_sentinel_floor(floor).unwrap(), floor);
        }
    }

    /// A mistyped floor is not a trap: the refusal names the file to move.
    #[test]
    fn a_mistaken_floor_request_can_be_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        floored_start(&path, Some(147_434_900), Some("opened")).unwrap();
        let error = floored_start(&path, Some(14_743_490), None).unwrap_err().to_string();
        let request = vote_floor_request_path(&path);
        assert!(error.contains(&request.display().to_string()), "{error}");
        std::fs::remove_file(&request).unwrap();
        assert_eq!(
            floored_start(&path, Some(14_743_490), None).unwrap(),
            VoteFloorPlan::Floor(14_743_490)
        );
    }

    /// A temporary file left by a kill is neither read nor in the way.
    #[test]
    fn a_torn_temporary_floor_request_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let tmp = vote_floor_request_path(&path).with_extension("tmp");
        std::fs::write(&tmp, b"N42-VOTE-FLOOR-REQUEST 99999999999 and a longer tail").unwrap();
        assert_eq!(load_vote_floor_request(&path).unwrap(), None);
        begin_vote_floor_request(&path, JournalState::Missing, Some(12)).unwrap();
        assert_eq!(load_vote_floor_request(&path).unwrap(), Some(12));
        assert!(!tmp.exists());
    }

    #[test]
    fn a_damaged_floor_request_refuses_every_start() {
        for bytes in [&b""[..], b"9000\n", b"N42-VOTE-FLOOR-REQUEST 90", b"N42-VOTE-FLOOR-REQUEST x\n", b"\xff\xfe"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            std::fs::write(vote_floor_request_path(&path), bytes).unwrap();
            for floor in [None, Some(u64::MAX - 1)] {
                assert!(floored_start(&path, floor, None).is_err());
            }
        }
    }

    #[test]
    fn the_vote_floor_flag_is_taken_out_of_the_command_line() {
        let args = |list: &[&str]| {
            list.iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };
        let (rest, floor) = take_vote_floor_flag(args(&[
            "n42-node",
            "node",
            "--consensus.vote-floor",
            "212",
            "--port",
            "1",
        ]))
        .unwrap();
        assert_eq!(
            (rest, floor),
            (args(&["n42-node", "node", "--port", "1"]), Some(212))
        );
        let (rest, floor) =
            take_vote_floor_flag(args(&["n42-node", "--consensus.vote-floor=0"])).unwrap();
        assert_eq!((rest, floor), (args(&["n42-node"]), Some(0)));
        let (rest, floor) =
            take_vote_floor_flag(args(&["n42-node", "--consensus.vote-floorx=3"])).unwrap();
        assert_eq!(
            (rest, floor),
            (args(&["n42-node", "--consensus.vote-floorx=3"]), None)
        );
        for bad in [
            &["n42-node", "--consensus.vote-floor"][..],
            &["n42-node", "--consensus.vote-floor", "x"],
            &["n42-node", "--consensus.vote-floor=-1"],
            &[
                "n42-node",
                "--consensus.vote-floor=1",
                "--consensus.vote-floor",
                "1",
            ],
        ] {
            assert!(take_vote_floor_flag(args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_flag_and_the_variable_must_agree() {
        assert_eq!(combine_operator_floor(None, None).unwrap(), None);
        assert_eq!(combine_operator_floor(Some(5), None).unwrap(), Some(5));
        assert_eq!(combine_operator_floor(None, Some(5)).unwrap(), Some(5));
        assert_eq!(combine_operator_floor(Some(5), Some(5)).unwrap(), Some(5));
        assert!(combine_operator_floor(Some(5), Some(6)).is_err());
    }

    use super::*;
    use n42_primitives::consensus::QuorumCertificate;

    fn lock_at(view: u64) -> QuorumCertificate {
        QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(0x2A),
            ..QuorumCertificate::genesis()
        }
    }

    #[test]
    fn durable_lock_survives_restart_and_outranks_a_stale_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(load_durable_lock(&path).unwrap(), None);

        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock(&lock_at(7)).unwrap();
        log.record_lock(&lock_at(9)).unwrap();
        drop(log);

        let durable = load_durable_lock(&path).unwrap();
        assert_eq!(durable, Some(lock_at(9)));
        assert_eq!(higher_lock(lock_at(5), durable.clone()).view, 9);
        assert_eq!(higher_lock(lock_at(12), durable).view, 12);
        assert_eq!(higher_lock(lock_at(5), None).view, 5);
    }

    /// Lock-journal guard: the lock a restart honours is never below the
    /// journal's last CommitVote view, and two lock copies at one view must
    /// name one block.
    #[test]
    fn restart_lock_refuses_a_lock_below_the_commit_watermark_or_split_copies() {
        // At or above the watermark, from either copy: the higher one.
        assert_eq!(
            restart_lock(lock_at(9), Some(lock_at(7)), 9).unwrap().view,
            9
        );
        assert_eq!(
            restart_lock(lock_at(5), Some(lock_at(9)), 9).unwrap().view,
            9
        );
        assert_eq!(restart_lock(lock_at(12), None, 9).unwrap().view, 12);
        assert_eq!(
            restart_lock(QuorumCertificate::genesis(), None, 0)
                .unwrap()
                .view,
            0
        );
        // Both copies below the watermark: refused, naming both values.
        let refusal = restart_lock(lock_at(5), Some(lock_at(7)), 9).unwrap_err();
        assert!(
            refusal.contains("view 7") && refusal.contains("view 9"),
            "{refusal}"
        );
        assert!(
            refusal.contains("consensus state inconsistent")
                && refusal.contains("do not delete files or lower the floor")
                && refusal.contains(NEW_DIRECTORY_HELP),
            "{refusal}"
        );
        assert!(restart_lock(QuorumCertificate::genesis(), None, 1).is_err());
        // One view, two blocks: refused, even above the watermark.
        let other = QuorumCertificate {
            block_hash: B256::repeat_byte(0x3B),
            ..lock_at(9)
        };
        let refusal = restart_lock(lock_at(9), Some(other.clone()), 4).unwrap_err();
        assert!(
            refusal.contains("view 9") && refusal.contains("different blocks"),
            "{refusal}"
        );
        // The same block in both copies is not a split.
        assert_eq!(restart_lock(other.clone(), Some(other), 9).unwrap().view, 9);
    }

    #[test]
    fn damaged_durable_lock_fails_instead_of_releasing_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock(&lock_at(9)).unwrap();
        drop(log);

        let lock_file = durable_lock_path(&path);
        let mut bytes = std::fs::read(&lock_file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&lock_file, &bytes).unwrap();
        assert!(load_durable_lock(&path).is_err());

        std::fs::write(&lock_file, b"N42").unwrap();
        assert!(load_durable_lock(&path).is_err());
    }

    /// devlog-283: the committed-head marker round-trips, stays monotone
    /// across a reopen, and a damaged frame is an error.
    #[test]
    fn committed_head_marker_is_monotone_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(load_committed_head(&path).unwrap(), None);
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_committed_head(&lock_at(7)).unwrap();
        log.record_committed_head(&lock_at(9)).unwrap();
        drop(log);
        assert_eq!(load_committed_head(&path).unwrap(), Some(lock_at(9)));
        // A reopened log (a restarted engine starts from view 0) never moves
        // the marker down or rewrites it at the same view.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_committed_head(&lock_at(4)).unwrap();
        let same_view = QuorumCertificate {
            block_hash: B256::repeat_byte(0x3C),
            ..lock_at(9)
        };
        log.record_committed_head(&same_view).unwrap();
        assert_eq!(load_committed_head(&path).unwrap(), Some(lock_at(9)));
        drop(log);

        let marker = committed_head_path(&path);
        let mut bytes = std::fs::read(&marker).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&marker, &bytes).unwrap();
        assert!(load_committed_head(&path).is_err());
        std::fs::write(&marker, b"N42").unwrap();
        assert!(load_committed_head(&path).is_err());
        // The lock file is a different frame and never reads as a marker.
        std::fs::write(&marker, encode_durable_lock(&lock_at(9), None).unwrap()).unwrap();
        assert!(load_committed_head(&path).is_err());
    }

    #[test]
    fn vote_log_open_initializes_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(load_last_vote_views(&path).unwrap(), (0, 0));
        let _ = FileVoteLog::open(path.clone()).unwrap();
        assert_eq!(load_last_vote_views(&path).unwrap(), (0, 0));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), VOTE_LOG_BYTES);
    }

    #[test]
    fn vote_log_records_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote(42).unwrap();
        log.record_commit_vote(41).unwrap();
        // Drop the writer to release the file handle, then load.
        drop(log);
        assert_eq!(load_last_vote_views(&path).unwrap(), (42, 41));
    }

    #[test]
    fn vote_log_overwrites_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        for v in [1u64, 5, 100, u64::MAX] {
            log.record_vote(v).unwrap();
            log.record_commit_vote(v.saturating_sub(1)).unwrap();
            // File stays exactly 16 bytes — overwrite, not append.
            assert_eq!(std::fs::metadata(&path).unwrap().len(), VOTE_LOG_BYTES);
        }
        drop(log);
        assert_eq!(
            load_last_vote_views(&path).unwrap(),
            (u64::MAX, u64::MAX - 1)
        );
    }

    /// S1: every watermark is monotonic on disk. A lower write (a restart
    /// from a stale snapshot signing at a lower view) leaves the higher
    /// value, read back through a fresh open; the AM43 floor sentinel is
    /// still replaceable by a real floor, which then only rises.
    #[test]
    fn vote_log_watermarks_never_go_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        {
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote(9).unwrap();
            log.record_commit_vote(8).unwrap();
            log.record_timeout(7).unwrap();
            log.record_vote_floor(6).unwrap();
        }
        {
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_timeout(3).unwrap();
            log.record_vote(2).unwrap();
            log.record_commit_vote(1).unwrap();
            log.record_vote_floor(4).unwrap();
            // Equal values are rewritten (a repeat retries the sync).
            log.record_timeout(7).unwrap();
        }
        let _reopened = FileVoteLog::open(path.clone()).unwrap();
        assert_eq!(
            load_vote_log(&path).unwrap(),
            VoteLogRecord {
                last_voted_view: 9,
                last_commit_voted_view: 8,
                last_timeout_view: 7,
                vote_floor: 6,
            }
        );

        let floor_path = dir.path().join("floor_vote_log.bin");
        let log = FileVoteLog::open(floor_path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        log.record_vote_floor(5).unwrap();
        log.record_vote_floor(2).unwrap();
        // The sentinel never goes over a real floor.
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        drop(log);
        assert_eq!(load_vote_log(&floor_path).unwrap().vote_floor, 5);
    }

    #[test]
    fn vote_log_round_trip_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        {
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote(7).unwrap();
            log.record_commit_vote(6).unwrap();
        }
        // Reopen and verify the previous record persists.
        assert_eq!(load_last_vote_views(&path).unwrap(), (7, 6));
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote(8).unwrap();
        log.record_commit_vote(9).unwrap();
        drop(log);
        assert_eq!(load_last_vote_views(&path).unwrap(), (8, 9));
    }

    #[test]
    fn vote_log_migrates_legacy_r1_record_conservatively() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        std::fs::write(&path, 17u64.to_le_bytes()).unwrap();

        assert_eq!(
            load_last_vote_views(&path).unwrap(),
            (17, 17),
            "legacy reads must conservatively treat R2 as already voted"
        );
        let _ = FileVoteLog::open(path.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), VOTE_LOG_BYTES);
        assert_eq!(load_last_vote_views(&path).unwrap(), (17, 17));
    }

    #[test]
    fn vote_log_records_timeout_view_e7a() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        {
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote(5).unwrap();
            log.record_commit_vote(5).unwrap();
            log.record_timeout(6).unwrap();
        }
        let record = load_vote_log(&path).unwrap();
        assert_eq!(
            record,
            VoteLogRecord {
                last_voted_view: 5,
                last_commit_voted_view: 5,
                last_timeout_view: 6,
                vote_floor: 0,
            }
        );
        // The R1/R2 accessor is unchanged by the new field.
        assert_eq!(load_last_vote_views(&path).unwrap(), (5, 5));
    }

    #[test]
    fn vote_log_without_timeout_field_loads_as_no_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let mut v2 = 9u64.to_le_bytes().to_vec();
        v2.extend_from_slice(&8u64.to_le_bytes());
        std::fs::write(&path, &v2).unwrap();

        let expected = VoteLogRecord {
            last_voted_view: 9,
            last_commit_voted_view: 8,
            last_timeout_view: 0,
            vote_floor: 0,
        };
        assert_eq!(load_vote_log(&path).unwrap(), expected);
        // Opening extends the 16-byte file with a zero timeout field.
        let log = FileVoteLog::open(path.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), VOTE_LOG_BYTES);
        assert_eq!(load_vote_log(&path).unwrap(), expected);
        log.record_timeout(10).unwrap();
        drop(log);
        assert_eq!(load_vote_log(&path).unwrap().last_timeout_view, 10);
        assert_eq!(load_last_vote_views(&path).unwrap(), (9, 8));

        // The legacy 8-byte file has no timeout either.
        let legacy = dir.path().join("legacy.bin");
        std::fs::write(&legacy, 4u64.to_le_bytes()).unwrap();
        assert_eq!(load_vote_log(&legacy).unwrap().last_timeout_view, 0);
        let _ = FileVoteLog::open(legacy.clone()).unwrap();
        assert_eq!(std::fs::metadata(&legacy).unwrap().len(), VOTE_LOG_BYTES);
        assert_eq!(
            load_vote_log(&legacy).unwrap(),
            VoteLogRecord {
                last_voted_view: 4,
                last_commit_voted_view: 4,
                last_timeout_view: 0,
                vote_floor: 0,
            }
        );
    }

    #[test]
    fn am43_plan_vote_floor_interim_rule() {
        use n42_consensus::VOTE_FLOOR_UNKNOWN;
        let present = |floor| {
            JournalState::Present(VoteLogRecord {
                last_voted_view: 9,
                last_commit_voted_view: 9,
                last_timeout_view: 0,
                vote_floor: floor,
            })
        };
        let missing = JournalState::Missing;
        // No journal and no knob: abstain on Profile 1, nothing elsewhere.
        assert_eq!(plan_vote_floor(missing, None, true), VoteFloorPlan::Abstain);
        assert_eq!(plan_vote_floor(missing, None, false), VoteFloorPlan::None);
        // The knob is the floor, 0 included.
        assert_eq!(
            plan_vote_floor(missing, Some(0), true),
            VoteFloorPlan::Floor(0)
        );
        assert_eq!(
            plan_vote_floor(missing, Some(12), true),
            VoteFloorPlan::Floor(12)
        );
        // ...and never lowers a journal's floor; a higher knob raises it.
        assert_eq!(
            plan_vote_floor(present(20), Some(12), true),
            VoteFloorPlan::Floor(20)
        );
        assert_eq!(
            plan_vote_floor(present(20), Some(30), true),
            VoteFloorPlan::Floor(30)
        );
        // A journal that recorded an abstaining start abstains again, unless
        // the knob is set now.
        assert_eq!(
            plan_vote_floor(present(VOTE_FLOOR_UNKNOWN), None, false),
            VoteFloorPlan::Abstain
        );
        assert_eq!(
            plan_vote_floor(present(VOTE_FLOOR_UNKNOWN), Some(5), true),
            VoteFloorPlan::Floor(5)
        );
        // A journal: its floor, or nothing beyond the vote clocks.
        assert_eq!(
            plan_vote_floor(present(7), None, true),
            VoteFloorPlan::Floor(7)
        );
        assert_eq!(plan_vote_floor(present(0), None, true), VoteFloorPlan::None);
    }

    #[test]
    fn am43_classify_journal_refuses_damaged_or_partial_stores() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        // Absent.
        assert_eq!(classify_journal(&path).unwrap(), JournalState::Missing);
        // Empty file, and the all-zero file this client creates.
        std::fs::write(&path, b"").unwrap();
        assert_eq!(classify_journal(&path).unwrap(), JournalState::Missing);
        drop(FileVoteLog::open(path.clone()).unwrap());
        assert_eq!(classify_journal(&path).unwrap(), JournalState::Missing);
        // A record makes it present.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_timeout(3).unwrap();
        drop(log);
        assert!(matches!(
            classify_journal(&path).unwrap(),
            JournalState::Present(VoteLogRecord {
                last_timeout_view: 3,
                ..
            })
        ));
        // Truncated vote log.
        std::fs::write(&path, [1u8; 12]).unwrap();
        assert!(classify_journal(&path).is_err());
        // A durable lock without any vote record is partial.
        std::fs::remove_file(&path).unwrap();
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock(&lock_at(4)).unwrap();
        drop(log);
        assert!(classify_journal(&path).is_err());
        // A damaged lock.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote(4).unwrap();
        drop(log);
        assert!(classify_journal(&path).is_ok());
        std::fs::write(durable_lock_path(&path), b"N42junk").unwrap();
        assert!(classify_journal(&path).is_err());
    }

    /// §5.1(b): a durable lock beside an all-zero vote log is a missing
    /// journal only when the log carries the journal-open marker; without it
    /// (a truly partial journal) or with the log gone it is refused, and a
    /// damaged marker is refused. The marker changes no field, no floor and
    /// no plan.
    #[test]
    fn am43_journal_open_marker_admits_a_lock_beside_an_empty_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert!(!load_journal_open(&path).unwrap());
        record_journal_open(&path).unwrap();
        record_journal_open(&path).unwrap(); // idempotent
        assert!(load_journal_open(&path).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 40);
        assert_eq!(&bytes[..32], &[0u8; 32]);
        assert_eq!(&bytes[32..], b"N42OPEN1");
        assert_eq!(load_vote_log(&path).unwrap(), VoteLogRecord::default());

        // Lock beside the marked all-zero log: missing; plans unchanged.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock(&lock_at(4)).unwrap();
        drop(log);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 40);
        assert_eq!(classify_journal(&path).unwrap(), JournalState::Missing);
        assert_eq!(
            plan_vote_floor(classify_journal(&path).unwrap(), None, false),
            VoteFloorPlan::None
        );
        assert_eq!(
            plan_vote_floor(classify_journal(&path).unwrap(), None, true),
            VoteFloorPlan::Abstain
        );

        // Records keep the marker and the length; the floor field is the floor.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote(5).unwrap();
        log.record_vote_floor(7).unwrap();
        drop(log);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 40);
        assert!(load_journal_open(&path).unwrap());
        assert!(matches!(
            classify_journal(&path).unwrap(),
            JournalState::Present(VoteLogRecord {
                last_voted_view: 5,
                vote_floor: 7,
                ..
            })
        ));
        // A log with records is never marked.
        std::fs::write(&path, 5u64.to_le_bytes().repeat(4)).unwrap();
        assert!(record_journal_open(&path).is_err());

        // The log gone, or the unmarked all-zero log: refused.
        std::fs::remove_file(&path).unwrap();
        let error = classify_journal(&path).unwrap_err().to_string();
        assert!(error.contains("partial (AM43)"), "{error}");
        for text in [
            "Do not delete or move locked_qc.bin",
            "Never put a copy of vote_log.bin",
            "new data directory",
            "ONE member at a time",
            "lock on disk is above the highest committed view",
        ] {
            assert!(error.contains(text), "{text}: {error}");
        }
        std::fs::write(&path, [0u8; 32]).unwrap();
        assert!(classify_journal(&path).is_err());

        // A damaged marker is refused by every reader.
        let mut damaged = [0u8; 40];
        damaged[32..].copy_from_slice(b"N42OPEN2");
        std::fs::write(&path, damaged).unwrap();
        assert!(load_vote_log(&path).is_err());
        assert!(load_journal_open(&path).is_err());
        assert!(classify_journal(&path).is_err());
        assert!(record_journal_open(&path).is_err());
    }

    #[test]
    fn am43_vote_floor_field_round_trips_and_older_files_load_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let mut v3 = Vec::new();
        for field in [5u64, 5, 6] {
            v3.extend_from_slice(&field.to_le_bytes());
        }
        std::fs::write(&path, &v3).unwrap();
        assert_eq!(load_vote_log(&path).unwrap().vote_floor, 0);
        let log = FileVoteLog::open(path.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), VOTE_LOG_BYTES);
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        log.record_vote_floor(9).unwrap();
        drop(log);
        assert_eq!(
            load_vote_log(&path).unwrap(),
            VoteLogRecord {
                last_voted_view: 5,
                last_commit_voted_view: 5,
                last_timeout_view: 6,
                vote_floor: 9,
            }
        );
    }

    #[test]
    fn vote_log_rejects_corrupt_lengths() {
        let dir = tempfile::tempdir().unwrap();
        // 40 bytes is valid only with the journal-open mark; all zero is not.
        for len in [1usize, 7, 9, 15, 17, 23, 25, 31, 33, 39, 40, 41] {
            let path = dir.path().join(format!("vote_log_{len}.bin"));
            std::fs::write(&path, vec![0u8; len]).unwrap();
            assert!(load_last_vote_views(&path).is_err());
            assert!(FileVoteLog::open(path).is_err());
        }
    }

    fn genesis_snapshot(current_view: u64) -> ConsensusSnapshot {
        ConsensusSnapshot {
            version: SNAPSHOT_VERSION,
            current_view,
            locked_qc: QuorumCertificate::genesis(),
            last_committed_qc: QuorumCertificate::genesis(),
            consecutive_timeouts: 0,
            timeout_count_view: 0,
            scheduled_epoch_transition: None,
            authorized_verifiers: Vec::new(),
            committed_block_count: 0,
            last_voted_view: 0,
            last_commit_voted_view: 0,
            current_epoch_validators: None,
            execution_validated_head_view: 0,
            execution_validated_head_hash: B256::ZERO,
        }
    }

    #[test]
    fn test_save_and_load_snapshot() {
        let dir = std::env::temp_dir().join("n42-test-persistence");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            consecutive_timeouts: 3,
            ..genesis_snapshot(42)
        };
        save_consensus_state(&path, &snapshot).expect("save should succeed");
        assert!(path.exists());

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.version, SNAPSHOT_VERSION);
        assert_eq!(loaded.current_view, 42);
        assert_eq!(loaded.consecutive_timeouts, 3);
        assert_eq!(loaded.locked_qc.view, 0);
        assert_eq!(loaded.last_voted_view, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM48 1.5b SAVE guard (PR #170 second review, item 5): a snapshot
    /// with its lock above its view is refused. The file on disk keeps the
    /// earlier snapshot and its lock (a refusal never writes a cleared or
    /// lowered lock), the refusal is counted, and debug builds assert.
    #[test]
    fn a_save_with_the_lock_above_the_view_is_refused_and_keeps_the_file() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consensus_state.json");
        let earlier = ConsensusSnapshot {
            locked_qc: lock_at(9),
            ..genesis_snapshot(10)
        };
        save_consensus_state(&path, &earlier).unwrap();
        let before = std::fs::read(&path).unwrap();

        let above = ConsensusSnapshot {
            locked_qc: lock_at(12),
            ..genesis_snapshot(11)
        };
        let outcome = std::panic::catch_unwind(|| save_consensus_state(&path, &above));
        match outcome {
            Ok(result) => {
                if cfg!(debug_assertions) {
                    panic!("debug builds assert on a SAVE guard hit");
                }
                let error = result.expect_err("a lock above the view is refused");
                assert!(
                    error
                        .to_string()
                        .contains("locked_qc.view (12) > current_view (11)")
                );
            }
            Err(panic) => {
                if !cfg!(debug_assertions) {
                    panic!("release builds never panic: {panic:?}");
                }
                let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
                assert!(message.contains("AM48 1.5b SAVE guard"), "{message}");
            }
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the file is untouched"
        );
        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!((loaded.current_view, loaded.locked_qc.view), (10, 9));
        assert!(!path.with_extension("json.tmp").exists());
        let refused =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_am48_snapshot_save_refused_total").then_some(value)
                });
        assert_eq!(refused, Some(DebugValue::Counter(1)));
    }

    /// AM50 (PR #170 second review, LOW-A): the restore corruption marker
    /// written through the vote-log sink refuses the next start with an
    /// operator message; without it the start goes ahead. The marker is a
    /// node state file (CP1 init refuses a directory holding it).
    #[test]
    fn the_restore_corruption_marker_refuses_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log_path = dir.path().join("vote_log.bin");
        assert_eq!(refuse_restore_corruption_marker(&vote_log_path), Ok(()));
        let log = FileVoteLog::open(vote_log_path.clone()).unwrap();
        log.record_restore_corruption(31, "AM50: the lock QC fails its check")
            .unwrap();
        let marker = dir.path().join(RESTORE_CORRUPTION_MARKER_FILE);
        assert_eq!(restore_corruption_marker_path(&vote_log_path), marker);
        let record = std::fs::read_to_string(&marker).unwrap();
        assert!(record.contains("qc_view: 31"), "{record}");
        assert!(record.contains(NEW_DIRECTORY_HELP), "{record}");
        let refusal = refuse_restore_corruption_marker(&vote_log_path).unwrap_err();
        assert!(refusal.contains(&marker.display().to_string()), "{refusal}");
        // The record holds the advice too: the refusal must give its own.
        let (advice, _) = refusal.split_once("Record").unwrap();
        assert!(advice.contains(NEW_DIRECTORY_HELP), "{refusal}");
        assert!(refusal.contains("qc_view: 31"), "{refusal}");
        // Cleared by the operator: the start goes ahead.
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(refuse_restore_corruption_marker(&vote_log_path), Ok(()));
    }

    /// A snapshot written without `consecutive_timeouts` still loads, with
    /// the back-off count read as 0.
    #[test]
    fn snapshot_without_consecutive_timeouts_reads_as_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consensus_state.json");
        let snapshot = ConsensusSnapshot {
            consecutive_timeouts: 5,
            ..genesis_snapshot(42)
        };
        let mut json = serde_json::to_value(&snapshot).unwrap();
        assert!(
            json.as_object_mut()
                .unwrap()
                .remove("consecutive_timeouts")
                .is_some()
        );
        std::fs::write(&path, serde_json::to_string_pretty(&json).unwrap()).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.current_view, 42);
        assert_eq!(loaded.consecutive_timeouts, 0);
    }

    /// `timeout_count_view` round-trips; a snapshot written before the field
    /// (keeping its count) loads with it as 0.
    #[test]
    fn snapshot_timeout_count_view_round_trips_and_defaults_to_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consensus_state.json");
        let snapshot = ConsensusSnapshot {
            consecutive_timeouts: 3,
            timeout_count_view: 41,
            ..genesis_snapshot(42)
        };
        save_consensus_state(&path, &snapshot).unwrap();
        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(
            (loaded.consecutive_timeouts, loaded.timeout_count_view),
            (3, 41)
        );

        let mut json = serde_json::to_value(&snapshot).unwrap();
        assert!(
            json.as_object_mut()
                .unwrap()
                .remove("timeout_count_view")
                .is_some()
        );
        std::fs::write(&path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(
            (loaded.consecutive_timeouts, loaded.timeout_count_view),
            (3, 0)
        );
    }

    /// The timeout-count journal round-trips beside the vote log, is
    /// overwritten in place, and leaves the vote log's 32-byte format alone.
    #[test]
    fn timeout_count_journal_round_trips_without_touching_the_vote_log() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log_path = dir.path().join("vote_log.bin");
        assert_eq!(load_timeout_count(&vote_log_path), None, "absent");
        let log = FileVoteLog::open(vote_log_path.clone()).unwrap();
        log.record_timeout_count(7, 2).unwrap();
        assert_eq!(load_timeout_count(&vote_log_path), Some((7, 2)));
        log.record_timeout_count(9, 3).unwrap();
        assert_eq!(load_timeout_count(&vote_log_path), Some((9, 3)));
        assert_eq!(
            std::fs::metadata(timeout_count_path(&vote_log_path))
                .unwrap()
                .len(),
            TIMEOUT_COUNT_BYTES as u64
        );
        assert_eq!(
            std::fs::metadata(&vote_log_path).unwrap().len(),
            VOTE_LOG_BYTES
        );
        assert!(load_vote_log(&vote_log_path).unwrap().is_empty());
        // A reopened log (restart) overwrites the same record.
        drop(log);
        let log = FileVoteLog::open(vote_log_path.clone()).unwrap();
        log.record_timeout_count(10, 4).unwrap();
        assert_eq!(load_timeout_count(&vote_log_path), Some((10, 4)));
    }

    /// A damaged, torn or foreign record reads as absent: the snapshot's
    /// count is used, and the start is never refused.
    #[test]
    fn damaged_timeout_count_journal_reads_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log_path = dir.path().join("vote_log.bin");
        let path = timeout_count_path(&vote_log_path);
        let good = encode_timeout_count(5, 1);
        assert_eq!(decode_timeout_count(&good), Some((5, 1)));

        let mut flipped = good;
        flipped[9] ^= 1;
        let mut wrong_version = good;
        wrong_version[4] = 2;
        for bytes in [
            &flipped[..],
            &wrong_version[..],
            &good[..20],
            &[0u8; TIMEOUT_COUNT_BYTES][..],
            &[][..],
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(load_timeout_count(&vote_log_path), None);
        }
    }

    #[test]
    fn test_both_last_voted_views_persisted() {
        let dir = std::env::temp_dir().join("n42-test-last-voted");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            last_voted_view: 99,
            last_commit_voted_view: 98,
            ..genesis_snapshot(100)
        };
        save_consensus_state(&path, &snapshot).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.last_voted_view, 99);
        assert_eq!(loaded.last_commit_voted_view, 98);
        assert_eq!(loaded.current_view, 100);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_nonexistent_returns_none() {
        let path = std::env::temp_dir().join("n42-test-nonexistent-state.json");
        let _ = std::fs::remove_file(&path);
        assert!(load_consensus_state(&path).unwrap().is_none());
    }

    #[test]
    fn test_load_corrupt_returns_error() {
        let dir = std::env::temp_dir().join("n42-test-corrupt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");
        std::fs::write(&path, "not valid json {{{").unwrap();

        assert!(load_consensus_state(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_atomic_write_creates_parent_dirs() {
        let dir = std::env::temp_dir().join("n42-test-deep/nested/dirs");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("n42-test-deep"));
        let path = dir.join("consensus_state.json");

        save_consensus_state(&path, &genesis_snapshot(1)).expect("save should create parent dirs");
        assert!(path.exists());

        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("n42-test-deep"));
    }

    #[test]
    fn test_load_legacy_snapshot_without_version_fails_closed() {
        let dir = std::env::temp_dir().join("n42-test-legacy-version");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let mut json_value: serde_json::Value = serde_json::to_value(genesis_snapshot(10)).unwrap();
        json_value.as_object_mut().unwrap().remove("version");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        // A no-version snapshot is v1. Its safety state cannot be decoded by
        // the packed-bit format, so startup must require operator migration.
        assert!(load_consensus_state(&path).is_err());
        assert!(
            path.exists(),
            "failed recovery must preserve the operator's data"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_valid_snapshot() {
        assert!(genesis_snapshot(10).validate().is_ok());
    }

    #[test]
    fn test_validate_allows_bounded_vote_watermarks_ahead_of_snapshot_view() {
        assert!(
            ConsensusSnapshot {
                last_voted_view: 11,
                ..genesis_snapshot(10)
            }
            .validate()
            .is_ok()
        );
        assert!(
            ConsensusSnapshot {
                last_commit_voted_view: 11,
                ..genesis_snapshot(10)
            }
            .validate()
            .is_ok()
        );
        assert!(
            ConsensusSnapshot {
                last_commit_voted_view: 139,
                ..genesis_snapshot(10)
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn test_validate_locked_qc_exceeds_current_view() {
        let mut locked = QuorumCertificate::genesis();
        locked.view = 20;
        let snapshot = ConsensusSnapshot {
            current_view: 10,
            locked_qc: locked,
            ..genesis_snapshot(10)
        };
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn test_validate_committed_exceeds_locked() {
        let mut locked = QuorumCertificate::genesis();
        locked.view = 5;
        let mut committed = QuorumCertificate::genesis();
        committed.view = 8;
        let snapshot = ConsensusSnapshot {
            current_view: 10,
            locked_qc: locked,
            last_committed_qc: committed,
            ..genesis_snapshot(10)
        };
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn test_load_invalid_snapshot_rejected() {
        // Persist a snapshot whose locked_qc.view > current_view (violates invariant).
        let dir = std::env::temp_dir().join("n42-test-invalid-snapshot");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let mut locked = QuorumCertificate::genesis();
        locked.view = 99;
        let snapshot = ConsensusSnapshot {
            current_view: 10,
            locked_qc: locked,
            ..genesis_snapshot(10)
        };
        // Write without validation (bypass save_consensus_state sanity checks).
        let json = serde_json::to_string_pretty(&snapshot).unwrap();
        std::fs::write(&path, json).unwrap();

        let result = load_consensus_state(&path);
        assert!(
            result.is_err(),
            "load_consensus_state must reject a snapshot that fails validation"
        );
        let err = result.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("failed validation"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_invalid_snapshot_with_bad_staged_epoch_rejected() {
        let dir = std::env::temp_dir().join("n42-test-invalid-staged-epoch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            scheduled_epoch_transition: Some((1, vec![], 1)),
            ..genesis_snapshot(10)
        };
        std::fs::write(&path, serde_json::to_string_pretty(&snapshot).unwrap()).unwrap();

        let result = load_consensus_state(&path);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_invalid_snapshot_must_fail_startup_closed() {
        let dir = std::env::temp_dir().join("n42-test-invalid-snapshot-startup-fallback");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let mut locked = QuorumCertificate::genesis();
        locked.view = 99;
        let snapshot = ConsensusSnapshot {
            current_view: 10,
            locked_qc: locked,
            ..genesis_snapshot(10)
        };
        std::fs::write(&path, serde_json::to_string_pretty(&snapshot).unwrap()).unwrap();

        // The node propagates this error and refuses to restart without its
        // safety state; falling back to a fresh engine could double-sign.
        let startup_snapshot = load_consensus_state(&path);
        assert!(startup_snapshot.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_all_views_equal() {
        let mut locked = QuorumCertificate::genesis();
        locked.view = 5;
        let mut committed = QuorumCertificate::genesis();
        committed.view = 5;
        let snapshot = ConsensusSnapshot {
            current_view: 5,
            locked_qc: locked,
            last_committed_qc: committed,
            ..genesis_snapshot(5)
        };
        assert!(snapshot.validate().is_ok());
    }

    #[test]
    fn test_save_and_load_with_epoch_transition() {
        use alloy_primitives::Address;
        use n42_primitives::BlsSecretKey;

        fn test_key(seed: u8) -> BlsSecretKey {
            BlsSecretKey::key_gen(&[seed; 32]).expect("deterministic test key should be valid")
        }

        let dir = std::env::temp_dir().join("n42-test-epoch-transition");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let validators: Vec<_> = (0..4u8)
            .map(|i| {
                let sk = test_key(0x50 + i);
                ValidatorInfo {
                    address: Address::with_last_byte(42 + i),
                    bls_public_key: sk.public_key(),
                    p2p_peer_id: None,
                }
            })
            .collect();

        let snapshot = ConsensusSnapshot {
            consecutive_timeouts: 2,
            timeout_count_view: 0,
            scheduled_epoch_transition: Some((3, validators.clone(), 1)),
            ..genesis_snapshot(100)
        };

        save_consensus_state(&path, &snapshot).unwrap();
        let loaded = load_consensus_state(&path).unwrap().unwrap();

        assert_eq!(loaded.current_view, 100);
        let (epoch, validators, ft) = loaded.scheduled_epoch_transition.unwrap();
        assert_eq!(epoch, 3);
        assert_eq!(validators.len(), 4);
        assert_eq!(validators[0].address, Address::with_last_byte(42));
        assert_eq!(ft, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_consecutive_save_load_cycles() {
        let dir = std::env::temp_dir().join("n42-test-consecutive-saves");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        for view in [1u64, 10, 100, 1000] {
            save_consensus_state(&path, &genesis_snapshot(view)).unwrap();
        }

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.current_view, 1000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_legacy_snapshot_without_epoch_transition_fails_closed() {
        let dir = std::env::temp_dir().join("n42-test-legacy-no-epoch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            consecutive_timeouts: 1,
            ..genesis_snapshot(50)
        };
        let mut json_value: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        let obj = json_value.as_object_mut().unwrap();
        obj.remove("version");
        obj.remove("scheduled_epoch_transition");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        assert!(load_consensus_state(&path).is_err());
        assert!(path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_snapshot_v4_execution_validated_head_round_trip() {
        let dir = std::env::temp_dir().join("n42-test-v4-validated-head");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            execution_validated_head_view: 4242,
            execution_validated_head_hash: B256::repeat_byte(0x7E),
            ..genesis_snapshot(5000)
        };
        save_consensus_state(&path, &snapshot).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.version, SNAPSHOT_VERSION);
        assert_eq!(loaded.execution_validated_head_view, 4242);
        assert_eq!(
            loaded.execution_validated_head_hash,
            B256::repeat_byte(0x7E)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_head_view_requires_an_exact_hash_mapping() {
        let canonical = B256::repeat_byte(0xA1);
        let stale = B256::repeat_byte(0xB2);
        let mut snapshot = genesis_snapshot(105);
        snapshot.committed_block_count = 100;
        snapshot.last_committed_qc.view = 105;
        snapshot.last_committed_qc.block_hash = canonical;
        snapshot.execution_validated_head_view = 104;
        snapshot.execution_validated_head_hash = stale;

        let recovered = recover_execution_validated_head_view(&snapshot, canonical, 100, None)
            .expect("the matching committed QC proves the canonical view");
        assert_eq!(recovered, (105, "commit-qc-exact"));

        snapshot.last_committed_qc.block_hash = B256::repeat_byte(0xC3);
        let error = recover_execution_validated_head_view(&snapshot, canonical, 100, None)
            .expect_err("a mismatched hash/view pair must fail closed");
        assert!(error.contains("cannot map canonical head"));
    }

    #[test]
    fn restart_head_view_can_use_matching_evidence() {
        let canonical = B256::repeat_byte(0xA1);
        let mut snapshot = genesis_snapshot(105);
        snapshot.committed_block_count = 100;
        snapshot.execution_validated_head_view = 90;
        snapshot.execution_validated_head_hash = B256::repeat_byte(0xB2);

        assert_eq!(
            recover_execution_validated_head_view(
                &snapshot,
                canonical,
                101,
                Some((107, canonical)),
            )
            .unwrap(),
            (107, "evidence-exact")
        );
        assert!(
            recover_execution_validated_head_view(
                &snapshot,
                canonical,
                101,
                Some((107, B256::repeat_byte(0xD4))),
            )
            .is_err(),
            "evidence for another hash must not seed the guard"
        );
    }

    #[test]
    fn test_load_v3_snapshot_defaults_execution_validated_head() {
        let dir = std::env::temp_dir().join("n42-test-v3-to-v4-upgrade");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        // A v3 snapshot: valid, versioned 3, missing the v4 fields.
        let snapshot = genesis_snapshot(77);
        let mut json_value: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        let obj = json_value.as_object_mut().unwrap();
        obj.insert("version".into(), serde_json::json!(3));
        obj.remove("execution_validated_head_view");
        obj.remove("execution_validated_head_hash");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.version, 3, "a v3 snapshot loads unchanged");
        assert_eq!(
            loaded.execution_validated_head_view, 0,
            "missing v4 view field defaults to 0"
        );
        assert_eq!(
            loaded.execution_validated_head_hash,
            B256::ZERO,
            "missing v4 hash field defaults to zero"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_v4_snapshot_conservatively_recovers_r2_vote_view() {
        let dir = std::env::temp_dir().join("n42-test-v4-to-v5-upgrade");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            last_voted_view: 76,
            ..genesis_snapshot(77)
        };
        let mut json_value = serde_json::to_value(&snapshot).unwrap();
        let obj = json_value.as_object_mut().unwrap();
        obj.insert("version".into(), serde_json::json!(4));
        obj.remove("last_commit_voted_view");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.version, 4);
        assert_eq!(loaded.last_voted_view, 76);
        assert_eq!(loaded.last_commit_voted_view, 76);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_v5_snapshot_missing_r2_vote_view_fails_closed() {
        let dir = std::env::temp_dir().join("n42-test-v5-missing-r2-view");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        let mut json_value = serde_json::to_value(genesis_snapshot(77)).unwrap();
        json_value
            .as_object_mut()
            .unwrap()
            .remove("last_commit_voted_view");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        assert!(load_consensus_state(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_and_load_authorized_verifiers() {
        let dir = std::env::temp_dir().join("n42-test-authorized-verifiers");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let pubkey1 = [0x11u8; 48];
        let pubkey2 = [0x22u8; 48];
        let snapshot = ConsensusSnapshot {
            authorized_verifiers: vec![pubkey1, pubkey2],
            ..genesis_snapshot(55)
        };
        save_consensus_state(&path, &snapshot).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.authorized_verifiers.len(), 2);
        assert!(loaded.authorized_verifiers.contains(&pubkey1));
        assert!(loaded.authorized_verifiers.contains(&pubkey2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_and_load_empty_authorized_verifiers() {
        let dir = std::env::temp_dir().join("n42-test-empty-verifiers");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("consensus_state.json");

        let snapshot = ConsensusSnapshot {
            authorized_verifiers: vec![],
            ..genesis_snapshot(60)
        };
        save_consensus_state(&path, &snapshot).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert!(
            loaded.authorized_verifiers.is_empty(),
            "empty vec should round-trip correctly"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_invalid_hex_pubkey() {
        let dir = std::env::temp_dir().join("n42-test-invalid-hex-pubkey");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        // Build valid JSON with an invalid hex string in authorized_verifiers.
        let snapshot = genesis_snapshot(80);
        let mut json_value: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        json_value["authorized_verifiers"] = serde_json::json!(["not_valid_hex!!"]);
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        let result = load_consensus_state(&path);
        assert!(
            result.is_err(),
            "invalid hex in authorized_verifiers must cause a parse error"
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_wrong_length_hex_pubkey() {
        let dir = std::env::temp_dir().join("n42-test-wrong-len-hex-pubkey");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        // Valid hex but only 32 bytes (64 hex chars) instead of 48 bytes (96 hex chars).
        let short_hex = hex::encode([0xAAu8; 32]);
        let snapshot = genesis_snapshot(81);
        let mut json_value: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        json_value["authorized_verifiers"] = serde_json::json!([short_hex]);
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        let result = load_consensus_state(&path);
        assert!(
            result.is_err(),
            "wrong-length hex pubkey must cause a parse error"
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_legacy_snapshot_without_authorized_verifiers() {
        let dir = std::env::temp_dir().join("n42-test-legacy-no-verifiers");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        // Write a snapshot JSON that omits `authorized_verifiers` (legacy format).
        let snapshot = genesis_snapshot(77);
        let mut json_value: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        json_value
            .as_object_mut()
            .unwrap()
            .remove("authorized_verifiers");
        std::fs::write(&path, serde_json::to_string_pretty(&json_value).unwrap()).unwrap();

        let loaded = load_consensus_state(&path).unwrap().unwrap();
        assert_eq!(loaded.current_view, 77);
        assert!(
            loaded.authorized_verifiers.is_empty(),
            "missing field should default to empty vec"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execution_lineage_recovers_newest_exact_hash_view() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("consensus_state.json");
        let first = B256::repeat_byte(0x11);
        let second = B256::repeat_byte(0x22);

        append_execution_lineage_proof(&snapshot_path, 41, first).unwrap();
        append_execution_lineage_proof(&snapshot_path, 42, second).unwrap();
        append_execution_lineage_proof(&snapshot_path, 43, first).unwrap();

        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, first).unwrap(),
            Some((43, first))
        );
        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, second).unwrap(),
            Some((42, second))
        );
    }

    #[test]
    fn execution_lineage_tolerates_only_a_partial_final_record() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("consensus_state.json");
        let hash = B256::repeat_byte(0x33);
        append_execution_lineage_proof(&snapshot_path, 77, hash).unwrap();

        let path = execution_lineage_path(&snapshot_path);
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"N42Epartial").unwrap();
        file.sync_data().unwrap();

        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, hash).unwrap(),
            Some((77, hash))
        );
        let next_hash = B256::repeat_byte(0x34);
        append_execution_lineage_proof(&snapshot_path, 78, next_hash).unwrap();
        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, next_hash).unwrap(),
            Some((78, next_hash))
        );
        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, hash).unwrap(),
            Some((77, hash))
        );
    }

    #[test]
    fn execution_lineage_rejects_complete_record_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("consensus_state.json");
        let hash = B256::repeat_byte(0x44);
        append_execution_lineage_proof(&snapshot_path, 88, hash).unwrap();

        let path = execution_lineage_path(&snapshot_path);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 0x01;
        std::fs::write(path, bytes).unwrap();

        assert_eq!(
            recover_execution_lineage_proof(&snapshot_path, hash)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// Measures what `advance_execution_validated_head` costs per block.
    ///
    /// That function fsyncs a 60-byte lineage record and then rewrites the
    /// consensus snapshot, and it runs inline on the consensus loop for
    /// essentially every block. Whether that matters is a question about this
    /// machine's disk, not about the source, so measure it rather than argue:
    ///
    ///   cargo test -p n42-consensus-service --release persist_cost --     ///     --ignored --nocapture
    ///
    /// Read the result against the 8s slot budget. Anything in the low
    /// milliseconds is noise; tens of milliseconds per block would justify
    /// batching the lineage append or dropping the second snapshot write.
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn persist_cost_per_block() {
        const BLOCKS: u32 = 200;
        let dir = std::env::temp_dir().join("n42-persist-cost");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");

        // Warm the path so directory creation is not counted.
        save_consensus_state(&path, &genesis_snapshot(0)).unwrap();
        append_execution_lineage_proof(&path, 0, B256::ZERO).unwrap();

        let mut lineage_total = std::time::Duration::ZERO;
        let mut snapshot_total = std::time::Duration::ZERO;
        for view in 1..=BLOCKS as u64 {
            let hash = B256::repeat_byte(view as u8);

            let start = std::time::Instant::now();
            append_execution_lineage_proof(&path, view, hash).unwrap();
            lineage_total += start.elapsed();

            let snapshot = genesis_snapshot(view);
            let start = std::time::Instant::now();
            save_consensus_state(&path, &snapshot).unwrap();
            snapshot_total += start.elapsed();
        }

        let lineage_us = lineage_total.as_micros() as f64 / f64::from(BLOCKS);
        let snapshot_us = snapshot_total.as_micros() as f64 / f64::from(BLOCKS);
        let lineage_bytes = std::fs::metadata(execution_lineage_path(&path))
            .unwrap()
            .len();
        println!(
            "per block over {BLOCKS} blocks: lineage fsync {lineage_us:.0}us,              snapshot write+fsync+rename {snapshot_us:.0}us,              total {:.2}ms ({:.3}% of an 8s slot);              lineage file grew to {lineage_bytes} bytes",
            (lineage_us + snapshot_us) / 1000.0,
            (lineage_us + snapshot_us) / 80_000.0,
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Measures whether the append-only lineage log's growth threatens startup.
    ///
    /// `recover_execution_lineage_proof` reads the whole file and scans every
    /// record. At an 8s slot the log grows ~60 bytes per block — roughly
    /// 0.65 MB/day, 237 MB/year — so the question is whether a multi-year node
    /// pays a startup cost worth engineering around:
    ///
    ///   cargo test -p n42-consensus-service --release lineage_recovery_cost --     ///     --ignored --nocapture
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn lineage_recovery_cost_at_scale() {
        // One year at an 8s slot: 10,800 blocks/day * 365.
        const RECORDS: u64 = 3_942_000;
        let dir = std::env::temp_dir().join("n42-lineage-scale");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("consensus_state.json");
        let lineage = execution_lineage_path(&path);

        // Build the file in one buffered pass; the per-append fsync cost is
        // already measured by persist_cost_per_block.
        let target_hash = B256::repeat_byte(0xFE);
        let mut bytes = Vec::with_capacity(RECORDS as usize * EXECUTION_LINEAGE_RECORD_LEN);
        for view in 0..RECORDS {
            // Only the final record matches, which is the worst case: the scan
            // cannot stop early.
            let hash = if view == RECORDS - 1 {
                target_hash
            } else {
                B256::repeat_byte((view % 250) as u8)
            };
            let mut record = Vec::with_capacity(EXECUTION_LINEAGE_RECORD_LEN);
            record.extend_from_slice(EXECUTION_LINEAGE_MAGIC);
            record.extend_from_slice(&view.to_le_bytes());
            record.extend_from_slice(hash.as_slice());
            let checksum = blake3::hash(&record);
            record.extend_from_slice(&checksum.as_bytes()[..16]);
            bytes.extend_from_slice(&record);
        }
        let file_mb = bytes.len() as f64 / (1024.0 * 1024.0);
        std::fs::write(&lineage, &bytes).unwrap();
        drop(bytes);

        let start = std::time::Instant::now();
        let recovered = recover_execution_lineage_proof(&path, target_hash).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(recovered, Some((RECORDS - 1, target_hash)));

        println!(
            "recovering from {RECORDS} records ({file_mb:.1} MiB, ~1 year at an 8s slot)              took {}ms",
            elapsed.as_millis()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whatever the mark is, and in either directory; nothing is written.
    #[test]
    fn a_retired_directory_is_refused() {
        type Mark = fn(&Path);
        let marks: [Mark; 4] = [
            |path| std::fs::write(path, b"").unwrap(),
            |path| std::fs::write(path, b"{}").unwrap(),
            |path| std::fs::create_dir(path).unwrap(),
            |path| std::os::unix::fs::symlink("nowhere", path).unwrap(),
        ];
        for mark in marks {
            let (used, retired) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let dirs = [used.path(), retired.path()];
            refuse_retired(&dirs).unwrap();
            mark(&retired.path().join(RETIRED_FILE));
            let error = refuse_retired(&dirs).unwrap_err().to_string();
            assert!(error.contains("is retired"), "{error}");
            assert!(refuse_retired(&[retired.path(), used.path()]).is_err());
            assert_eq!(std::fs::read_dir(used.path()).unwrap().count(), 0);
            assert_eq!(std::fs::read_dir(retired.path()).unwrap().count(), 1);
        }
        refuse_retired(&[Path::new("/nonexistent/n42")]).unwrap();
    }

    #[test]
    fn each_chain_mode_refuses_the_datadir_of_the_other() {
        for native in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let datadir = dir.path().join("new");
            check_chain_mode(&datadir, native).unwrap();
            check_chain_mode(&datadir, native).unwrap();
            let error = check_chain_mode(&datadir, !native).unwrap_err().to_string();
            assert!(error.contains("made in mode"), "{error}");
            check_chain_mode(&datadir, native).unwrap();
        }
    }

}
