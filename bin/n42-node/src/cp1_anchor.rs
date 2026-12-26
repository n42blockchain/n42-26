//! The record `n42-init-snapshot` leaves in a node's data directory after a
//! CP1 checkpoint start (n42-rs `docs/CP1_CHECKPOINT_START.md`): which
//! committed block the execution layer starts at, the state root after it,
//! and `q`, the highest view of any certificate the bundle carried that
//! verified under the genesis set (section 6: a vote floor must be at least
//! `q + 2`).
//!
//! It is written last, after the execution layer, the QMDB base, the
//! executed fields of the pivot and the native headers, so its presence
//! marks a complete init. The node reads it on a Profile-1 start to take its
//! QMDB execution base from the pivot instead of from block zero.

use alloy_primitives::B256;
use n42_consensus_service::committed_head_resolver::AnchorRecord;
use n42_node::qmdb_state_root::{
    BaseAtStart, BaseCheck, DEFAULT_QMDB_REPLAY_DEPTH, Gov5QmdbStateRootStore, QmdbBase,
    QmdbBaseIdentity, base_file_path,
};
use n42_twig_core::qmdb_leaf_tree::QmdbLeafTree;
use std::path::{Path, PathBuf};

/// The file name, in the node's data directory (`N42_DATA_DIR`).
pub const CP1_ANCHOR_FILE: &str = "cp1-anchor.json";

/// The record's format tag.
pub const CP1_ANCHOR_FORMAT: &str = "n42-cp1-anchor/1";

/// The largest record the start reads to seed the anchor QC: well above an
/// SSZ Commit QC of the genesis set (hex in JSON) and the other fields.
pub const CP1_ANCHOR_SEED_MAX_BYTES: u64 = 256 * 1024;

/// What a CP1 init verified and wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cp1Anchor {
    /// [`CP1_ANCHOR_FORMAT`].
    pub format: String,
    /// The chain id of the genesis file.
    pub chain_id: u64,
    /// The genesis hash computed from the genesis file.
    pub genesis_hash: B256,
    /// P, the pivot: the execution layer's head after init.
    pub pivot_number: u64,
    /// hash(P).
    pub pivot_hash: B256,
    /// The state after P, `header(P+1).stateRoot`.
    pub post_state_root: B256,
    /// The block the anchor Commit QC names (P+1 or later).
    pub anchor_block_number: u64,
    /// Its hash.
    pub anchor_block_hash: B256,
    /// The anchor Commit QC's view.
    pub anchor_qc_view: u64,
    /// The highest view of any certificate in the bundle that verified: the
    /// anchor QC and every QC embedded in the shipped headers.
    pub q: u64,
    /// hash(P+1), the first block with a body (`n42_lowestAvailableBlock`).
    /// Absent in records written before CP1 section 7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_block_hash: Option<B256>,
    /// The anchor Commit QC (`commit-qc.bin`'s QC, SSZ-encoded), verified by
    /// the init. A start whose restored lock is genesis adopts it through the
    /// engine's QC jump, so the node starts at `anchor_qc_view + 1` instead
    /// of view 1. Absent in records written before the rule. Kept as raw
    /// JSON (a `0x` hex string when well formed) so that a malformed value
    /// never fails the record itself, only a start that needs the QC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_qc: Option<serde_json::Value>,
}

/// What a Profile-1 start whose restored lock is genesis does with the outcome
/// of [`Cp1Anchor::read_bound_anchor_qc`]: a start from a bundle
/// (`bundle_start`) goes on only with the bound anchor QC; one without a
/// bundle has none. `Err` refuses the start.
#[allow(dead_code)]
pub fn require_anchor_qc(
    read: Result<Option<n42_primitives::consensus::QuorumCertificate>, String>,
    bundle_start: bool,
) -> Result<Option<n42_primitives::consensus::QuorumCertificate>, String> {
    let reason = match read {
        Ok(None) if bundle_start => {
            "the record of the bundle this node was started from carries none".to_owned()
        }
        Ok(qc) => return Ok(qc),
        Err(error) => error,
    };
    Err(format!(
        "CP1 anchor QC not adopted: {reason}; refusing to start with the genesis lock. To recover, keep this data directory aside and initialise a new one from a bundle, with a vote floor above every view this key may ever have signed in, Timeouts included; one member at a time"
    ))
}

/// The anchor Commit QC's two uses at a Profile-1 start.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct StartAnchor {
    /// For the engine's QC jump: only while the restored lock is genesis.
    pub adopt: Option<n42_primitives::consensus::QuorumCertificate>,
    /// As a source of the committed head: at every start, `Err` when the record
    /// is there and cannot be used. A member that cast its first commit vote has
    /// a lock and may still have seen no commit but the anchor (ruling 60).
    pub committed: Option<AnchorRecord>,
}

/// Sorts the anchor for the start: `bound` is
/// [`Cp1Anchor::read_bound_anchor_qc`], `committed` is
/// [`Cp1Anchor::read_committed_anchor`]. With a genesis lock the rules of
/// [`require_anchor_qc`] hold for `bound`; another lock does not ask for it.
#[allow(dead_code)]
pub fn start_anchor(
    bound: Result<Option<n42_primitives::consensus::QuorumCertificate>, String>,
    committed: Option<AnchorRecord>,
    genesis_lock: bool,
    bundle_start: bool,
) -> Result<StartAnchor, String> {
    let adopt = if genesis_lock {
        require_anchor_qc(bound, bundle_start)?
    } else {
        None
    };
    Ok(StartAnchor { adopt, committed })
}

impl Cp1Anchor {
    /// The JSON-RPC bounds of a node started at this record (section 7).
    /// (Used by the node, not by the init binary.)
    #[allow(dead_code)]
    pub fn snapshot_bounds(&self) -> n42_node::cp1_rpc::SnapshotBounds {
        n42_node::cp1_rpc::SnapshotBounds::at(
            self.pivot_number,
            self.next_block_hash.unwrap_or_else(|| {
                if self.anchor_block_number == self.pivot_number + 1 {
                    self.anchor_block_hash
                } else {
                    B256::ZERO
                }
            }),
        )
    }
}

impl Cp1Anchor {
    /// The anchor Commit QC in its native form, if the record carries one.
    /// The caller hands it to the engine, which verifies it again before it
    /// moves the view. (Used by the node, not by the init binary.)
    #[allow(dead_code)]
    pub fn anchor_quorum_certificate(
        &self,
    ) -> eyre::Result<Option<n42_primitives::consensus::QuorumCertificate>> {
        let Some(value) = self.anchor_qc.as_ref() else {
            return Ok(None);
        };
        let bytes = value
            .as_str()
            .ok_or_else(|| eyre::eyre!("{CP1_ANCHOR_FILE}: anchor_qc is not a hex string"))
            .and_then(|text| {
                alloy_primitives::hex::decode(text)
                    .map_err(|error| eyre::eyre!("{CP1_ANCHOR_FILE}: anchor_qc: {error}"))
            })?;
        let qc = n42_network::h2_wire::decode_h2_qc(&bytes)
            .map_err(|error| eyre::eyre!("{CP1_ANCHOR_FILE}: anchor_qc: {error}"))?;
        if (qc.view, qc.block_hash) != (self.anchor_qc_view, self.anchor_block_hash) {
            return Err(eyre::eyre!(
                "{CP1_ANCHOR_FILE}: anchor_qc is view {} block {}, the record names view {} block {}",
                qc.view,
                qc.block_hash,
                self.anchor_qc_view,
                self.anchor_block_hash
            ));
        }
        n42_network::quorum_certificate_from_h2(qc)
            .map(Some)
            .map_err(|error| eyre::eyre!("{CP1_ANCHOR_FILE}: anchor_qc: {error}"))
    }

    /// The record's path in `data_dir`.
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(CP1_ANCHOR_FILE)
    }

    /// Reads the record from `data_dir`; `None` when there is none.
    pub fn read(data_dir: &Path) -> eyre::Result<Option<Self>> {
        let path = Self::path(data_dir);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(eyre::eyre!("{}: {error}", path.display())),
        };
        Self::parse(&path, &bytes).map(Some)
    }

    fn parse(path: &Path, bytes: &[u8]) -> eyre::Result<Self> {
        let anchor: Self = serde_json::from_slice(bytes)
            .map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
        if anchor.format != CP1_ANCHOR_FORMAT {
            return Err(eyre::eyre!(
                "{}: format {:?}, expected {CP1_ANCHOR_FORMAT:?}",
                path.display(),
                anchor.format
            ));
        }
        Ok(anchor)
    }

    /// The record when it is of this chain and carries an anchor QC; a bounded
    /// read.
    fn read_with_qc(
        data_dir: &Path,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<Option<Self>, String> {
        use std::io::Read as _;
        let path = Self::path(data_dir);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let too_large = |size: u64| {
            format!(
                "{}: {size} bytes, above the {CP1_ANCHOR_SEED_MAX_BYTES}-byte bound",
                path.display()
            )
        };
        let size = file
            .metadata()
            .map_err(|error| format!("{}: {error}", path.display()))?
            .len();
        if size > CP1_ANCHOR_SEED_MAX_BYTES {
            return Err(too_large(size));
        }
        // The bound holds even if the file grows after the size check.
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(CP1_ANCHOR_SEED_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if bytes.len() as u64 > CP1_ANCHOR_SEED_MAX_BYTES {
            return Err(too_large(bytes.len() as u64));
        }
        let anchor = Self::parse(&path, &bytes).map_err(|error| error.to_string())?;
        if anchor.anchor_qc.is_none() {
            return Ok(None);
        }
        if (anchor.chain_id, anchor.genesis_hash) != (chain_id, genesis_hash) {
            return Err(format!(
                "{CP1_ANCHOR_FILE} is for chain {} genesis {}, this node runs chain {chain_id} genesis {genesis_hash}",
                anchor.chain_id, anchor.genesis_hash
            ));
        }
        Ok(Some(anchor))
    }

    /// The anchor Commit QC as a source of the committed head: chain id, genesis
    /// and the QC count (the seed verifies its signatures), not what this node
    /// holds at its height. `None` without a record or a QC in it, `Err` when it
    /// cannot be read.
    ///
    /// Another canonical block at that height is an ERROR line and no
    /// divergence: forkchoice also moves to uncommitted blocks. With the anchor
    /// as C no vote goes to that block or above it. A fetched block below the
    /// stored head is not executed, so only the block journal leads the node back.
    #[allow(dead_code)]
    pub fn read_committed_anchor(
        data_dir: &Path,
        chain_id: u64,
        genesis_hash: B256,
        canonical_hash: impl Fn(u64) -> Option<B256>,
    ) -> Option<AnchorRecord> {
        let anchor = match Self::read_with_qc(data_dir, chain_id, genesis_hash) {
            Ok(anchor) => anchor?,
            Err(error) => {
                return Some(AnchorRecord {
                    height: None,
                    view: None,
                    qc: Err(error),
                });
            }
        };
        let (number, block) = (anchor.anchor_block_number, anchor.anchor_block_hash);
        if let Some(held) = canonical_hash(number).filter(|held| *held != block) {
            tracing::error!(
                target: "n42::cl::committed_head",
                number,
                anchor = %block,
                canonical = %held,
                "the canonical block at the CP1 anchor's height is not the committed one: no vote \
                 and no proposal goes to its chain. If the anchor's block is not in this node's \
                 block journal the node cannot return by itself and needs the operator (ruling 60)"
            );
        }
        let qc = anchor.anchor_quorum_certificate();
        Some(AnchorRecord {
            height: Some(number),
            view: Some(anchor.anchor_qc_view),
            qc: qc.map_err(|error| error.to_string()).transpose()?,
        })
    }

    /// The anchor Commit QC to seed a start with, read only when it binds to
    /// the snapshot this node holds; `Ok(None)` when there is no record or it
    /// carries no QC. `Err` gives the reason it does not bind; the node then
    /// refuses the start, as it does for a record without a QC.
    ///
    /// The QC binds when all of these hold:
    /// - the record is at most [`CP1_ANCHOR_SEED_MAX_BYTES`] (checked before
    ///   it is read) and parses;
    /// - its chain id and genesis are this node's;
    /// - its pivot P, hash(P) and the state root after P are the node's QMDB
    ///   execution base (`qmdb_base`), and hash(P) is the node's canonical
    ///   block P;
    /// - the anchor block links to that head: when the node holds the anchor
    ///   block's number, its canonical block there is the anchor block;
    ///   otherwise the anchor block is P+1, and it is the block the init
    ///   verified as P's child (`next_block_hash`);
    /// - the QC decodes and names the recorded anchor block and view.
    ///
    /// The engine verifies the QC's signatures again before it moves the view.
    /// (Used by the node, not by the init binary.)
    #[allow(dead_code)]
    pub fn read_bound_anchor_qc(
        data_dir: &Path,
        chain_id: u64,
        genesis_hash: B256,
        qmdb_base: Option<(u64, B256, B256)>,
        canonical_hash: impl Fn(u64) -> Option<B256>,
    ) -> Result<Option<n42_primitives::consensus::QuorumCertificate>, String> {
        let Some(anchor) = Self::read_with_qc(data_dir, chain_id, genesis_hash)? else {
            return Ok(None);
        };
        let base = (
            anchor.pivot_number,
            anchor.pivot_hash,
            anchor.post_state_root,
        );
        if qmdb_base != Some(base) {
            return Err(format!(
                "{CP1_ANCHOR_FILE} names pivot {} {} root {}, the node's QMDB execution base is {qmdb_base:?}",
                base.0, base.1, base.2
            ));
        }
        let held_pivot = canonical_hash(anchor.pivot_number);
        if held_pivot != Some(anchor.pivot_hash) {
            return Err(format!(
                "{CP1_ANCHOR_FILE} names pivot {} {}, the node's canonical block there is {held_pivot:?}",
                anchor.pivot_number, anchor.pivot_hash
            ));
        }
        match canonical_hash(anchor.anchor_block_number) {
            Some(held) if held == anchor.anchor_block_hash => {}
            Some(held) => {
                return Err(format!(
                    "the anchor QC names block {} {}, the node's canonical block there is {held}",
                    anchor.anchor_block_number, anchor.anchor_block_hash
                ));
            }
            None => {
                if anchor.anchor_block_number != anchor.pivot_number + 1
                    || anchor.next_block_hash != Some(anchor.anchor_block_hash)
                {
                    return Err(format!(
                        "the anchor QC names block {} {}, which is not P+1 = {} (child {:?}) and not in the node's canonical chain; this node starts only from a bundle whose anchor block is P+1, the block after its pivot",
                        anchor.anchor_block_number,
                        anchor.anchor_block_hash,
                        anchor.pivot_number + 1,
                        anchor.next_block_hash
                    ));
                }
            }
        }
        anchor
            .anchor_quorum_certificate()
            .map_err(|error| error.to_string())
    }

    /// The least vote floor of a chain whose members start from this import: two above the
    /// highest view of a certificate in it. The command names `head`, the block of the
    /// CommitQC that the member is locked on at the start: with a bundle the block AFTER
    /// the pivot. `Err` where it is another one, or its
    /// body or that CommitQC is missing: no member could go on from it then. (Used by the node, not
    /// by the init binary.)
    #[allow(dead_code)]
    pub fn first_start_floor(
        data_dir: &Path,
        chain_id: u64,
        genesis_hash: B256,
        head: (u64, B256),
    ) -> Result<u64, String> {
        let anchor = Self::read_with_qc(data_dir, chain_id, genesis_hash)?.ok_or_else(|| {
            "this directory holds no import with the CommitQC of the block after its head"
                .to_owned()
        })?;
        let after = (anchor.anchor_block_number, anchor.anchor_block_hash);
        if after != head {
            return Err(format!(
                "the command must name {}:{}, the block of the CommitQC of this import, on which the member is locked; it names {}:{}{}",
                after.0,
                after.1,
                head.0,
                head.1,
                if head == (anchor.pivot_number, anchor.pivot_hash) {
                    ", the block before it"
                } else {
                    ""
                }
            ));
        }
        if anchor.anchor_block_number != anchor.pivot_number + 1
            || anchor.next_block_hash != Some(anchor.anchor_block_hash)
        {
            return Err("the CommitQC of the import does not name the block after its head".into());
        }
        anchor
            .anchor_quorum_certificate()
            .map_err(|error| error.to_string())?
            .ok_or("the import holds no CommitQC")?;
        anchor
            .read_next_block(data_dir)?
            .ok_or("the import holds no body of the block after its head")?;
        Ok(anchor.q.saturating_add(2))
    }

    /// Writes the record into `data_dir` (temporary file, fsync, rename).
    /// (Used by the init binary, not by the node.)
    #[allow(dead_code)]
    pub fn write(&self, data_dir: &Path) -> eyre::Result<PathBuf> {
        use std::io::Write as _;
        let path = Self::path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(path)
    }
}

/// Block P+1 of a bundle that carried `next-block.rlp` (CP1 next-block
/// amendment, rule 4, second placement): stored beside the record, not in
/// the execution layer, and executed at the node's start by the normal
/// authorized catch-up import. The node removes it once that import ran,
/// whether it succeeded or not; on failure the peer paths supply P+1.
pub const CP1_NEXT_BLOCK_FILE: &str = "cp1-next-block.rlp";

/// The largest stored next block the start reads: the bound of a served
/// block on the wire.
pub const CP1_NEXT_BLOCK_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// The stored next block's path in `data_dir`.
pub fn next_block_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CP1_NEXT_BLOCK_FILE)
}

/// Writes the verified `next-block.rlp` bytes into `data_dir` (temporary
/// file, fsync, rename). The init writes it before the record, whose
/// presence marks a complete init. (Used by the init binary, not by the
/// node.)
#[allow(dead_code)]
pub fn write_next_block(data_dir: &Path, raw: &[u8]) -> eyre::Result<PathBuf> {
    use std::io::Write as _;
    let path = next_block_path(data_dir);
    let tmp = path.with_extension("rlp.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(raw)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

impl Cp1Anchor {
    /// The stored next block, read at the node's start: `Ok(None)` when
    /// there is none. `Err` gives the reason it is not used (the caller
    /// warns, removes the file and starts as without it: the peer paths
    /// supply P+1). The block is used only when:
    /// - the file is at most [`CP1_NEXT_BLOCK_MAX_BYTES`];
    /// - it decodes as a Profile-1 block whose body is bound to its header
    ///   (transactions root, rewards root, no verifiers, no fifth element);
    /// - its hash is the record's `next_block_hash`, the header P+1 the init
    ///   certified, and it is block P+1 on top of the record's pivot.
    ///
    /// (Used by the node, not by the init binary.)
    #[allow(dead_code)]
    pub fn read_next_block(
        &self,
        data_dir: &Path,
    ) -> Result<Option<n42_network::Gov5GossipBlock>, String> {
        use std::io::Read as _;
        let path = next_block_path(data_dir);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let mut raw = Vec::new();
        file.take(CP1_NEXT_BLOCK_MAX_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if raw.len() as u64 > CP1_NEXT_BLOCK_MAX_BYTES {
            return Err(format!(
                "{}: above the {CP1_NEXT_BLOCK_MAX_BYTES}-byte bound",
                path.display()
            ));
        }
        let block = n42_network::decode_profile1_block_rlp(&raw)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let Some(next_hash) = self.next_block_hash else {
            return Err(format!(
                "{} is present, but {CP1_ANCHOR_FILE} names no block P+1",
                path.display()
            ));
        };
        let found = (
            block.header.number,
            block.block_hash,
            block.header.parent_hash,
        );
        let expected = (self.pivot_number + 1, next_hash, self.pivot_hash);
        if found != expected {
            return Err(format!(
                "{} is block {} {} (parent {}); {CP1_ANCHOR_FILE} names block {} {} (parent {})",
                path.display(),
                found.0,
                found.1,
                found.2,
                expected.0,
                expected.1,
                expected.2
            ));
        }
        Ok(Some(block))
    }
}

/// The QMDB store of a Profile-1 node started by CP1: the base is the tree
/// at P that `n42-init-snapshot` verified and wrote beside the branch
/// checkpoint (`branch_state_path`), and it must be labelled with this
/// chain, P, hash(P) and the state root after P that `anchor` records.
/// Blocks the node executed since then are replayed from the checkpoint's
/// WAL as on any start, from the newest export that can be the base if there
/// is one ([`Gov5QmdbStateRootStore::persistent_on_newest_base`]); P's tree is
/// then not read. (Used by the node, and by the init binary's tests.)
#[allow(dead_code)]
pub fn open_cp1_qmdb_store(
    anchor: &Cp1Anchor,
    chain_id: u64,
    genesis_hash: B256,
    branch_state_path: &Path,
    committed: Option<B256>,
    check: BaseCheck<'_>,
) -> eyre::Result<(Gov5QmdbStateRootStore, BaseAtStart)> {
    if (anchor.chain_id, anchor.genesis_hash) != (chain_id, genesis_hash) {
        return Err(eyre::eyre!(
            "{CP1_ANCHOR_FILE} is for chain {} genesis {}, this node runs chain {chain_id} genesis {genesis_hash}",
            anchor.chain_id,
            anchor.genesis_hash
        ));
    }
    let base = base_file_path(branch_state_path);
    let header = std::fs::File::open(&base)
        .map_err(|error| error.to_string())
        .and_then(|file| QmdbLeafTree::read_leaf_form_header(file).map_err(|e| e.to_string()))
        .map_err(|error| eyre::eyre!("CP1 QMDB base {}: {error}", base.display()))?;
    let found = (
        header.chain_id,
        B256::from(header.genesis_hash),
        header.block_number,
        B256::from(header.block_hash),
        B256::from(header.root),
    );
    let expected = (
        chain_id,
        genesis_hash,
        anchor.pivot_number,
        anchor.pivot_hash,
        anchor.post_state_root,
    );
    if found != expected {
        return Err(eyre::eyre!(
            "CP1 QMDB base {} is chain {} genesis {} block {} {} root {}; {CP1_ANCHOR_FILE} names chain {} genesis {} block {} {} root {}",
            base.display(),
            found.0,
            found.1,
            found.2,
            found.3,
            found.4,
            expected.0,
            expected.1,
            expected.2,
            expected.3,
            expected.4
        ));
    }
    let origin = QmdbBase {
        identity: QmdbBaseIdentity {
            chain_id,
            genesis_hash,
            block_number: anchor.pivot_number,
        },
        hash: anchor.pivot_hash,
        root: anchor.post_state_root,
    };
    Gov5QmdbStateRootStore::persistent_on_newest_base(
        origin,
        || Ok(Gov5QmdbStateRootStore::read_base_file(&base)?.0),
        DEFAULT_QMDB_REPLAY_DEPTH,
        branch_state_path.to_path_buf(),
        committed,
        check,
    )
    .map_err(|error| eyre::eyre!("CP1 QMDB store: {error}"))
}

/// Installs the executed-fields log of a node started by CP1, with the pivot
/// P pinned besides genesis, and makes sure it holds P's executed fields.
///
/// P is the QMDB execution base: no block this node executes re-derives its
/// result. Header P+1 carries it, so the import (or build) of P+1 and the
/// restart check of a head at P read it from the log; the init filed it as
/// the log's first record. Pinned, it is never evicted from memory and every
/// compaction rewrites it, so a restart finds it however
/// many blocks followed P.
///
/// A log that lost it anyway (compacted by a node before the pin) is repaired
/// from the source the init took it from: header P+1, whose hash the record
/// names (`next_block_hash`) and which the node's native header store keeps
/// with every canonical header. The header must hash to that name, be block
/// P+1 with parent hash(P) and carry the recorded state root after P. Its
/// fields are then filed (durably, pinned) as P's. Without that header the
/// start is refused. Returns the number of records loaded.
#[allow(dead_code)]
pub fn install_cp1_executed_fields(
    anchor: &Cp1Anchor,
    genesis_hash: B256,
    genesis_header: &alloy_consensus::Header,
    executed_fields_log: &Path,
    native_header_store: &Path,
) -> eyre::Result<usize> {
    let loaded = n42_consensus::install_executed_fields_log_pinned(
        executed_fields_log,
        genesis_hash,
        genesis_header,
        &[anchor.pivot_hash],
    )
    .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    if n42_consensus::executed_fields(&anchor.pivot_hash).is_some() {
        return Ok(loaded);
    }
    let fields = pivot_fields_from_native_headers(anchor, native_header_store).map_err(|reason| {
        eyre::eyre!(
            "refusing to start: the CP1 pivot {} {} has no executed fields in {} and they cannot be recovered: {reason}",
            anchor.pivot_number,
            anchor.pivot_hash,
            executed_fields_log.display()
        )
    })?;
    n42_consensus::remember_executed_fields(anchor.pivot_hash, fields)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    tracing::warn!(
        target: "n42::profile1",
        pivot = anchor.pivot_number,
        pivot_hash = %anchor.pivot_hash,
        log = %executed_fields_log.display(),
        "the CP1 pivot's executed fields were missing from the log; refiled from header P+1 in the native header store"
    );
    Ok(loaded)
}

/// P's executed fields as header P+1 in the native header store at `path`
/// carries them, checked against the record; `Err` gives why there are none.
#[allow(dead_code)]
fn pivot_fields_from_native_headers(
    anchor: &Cp1Anchor,
    path: &Path,
) -> Result<n42_consensus::ExecutedFields, String> {
    let next_number = anchor.pivot_number + 1;
    let next_hash = anchor
        .next_block_hash
        .or((anchor.anchor_block_number == next_number).then_some(anchor.anchor_block_hash))
        .ok_or_else(|| format!("{CP1_ANCHOR_FILE} does not name block P+1"))?;
    if !path.is_file() {
        return Err(format!("no native header store at {}", path.display()));
    }
    let (store, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(path)
        .map_err(|error| format!("native header store {}: {error}", path.display()))?;
    // `get` re-checks that the stored encoding hashes to `next_hash`.
    let raw = store
        .get(&next_hash)
        .ok_or_else(|| format!("the native header store does not hold block P+1 {next_hash}"))?;
    let next = n42_chainspec::profile1::Profile1Header::decode(&raw)
        .map_err(|error| format!("block P+1 {next_hash}: {error}"))?;
    if next.hash() != next_hash
        || next.header.number != next_number
        || next.header.parent_hash != anchor.pivot_hash
    {
        return Err(format!(
            "the stored header {next_hash} is block {} with parent {}, not P+1 = {next_number} on {}",
            next.header.number, next.header.parent_hash, anchor.pivot_hash
        ));
    }
    let fields = n42_consensus::ExecutedFields::carried_by(&next.header);
    if fields.state_root != anchor.post_state_root {
        return Err(format!(
            "block P+1 {next_hash} carries state root {}, {CP1_ANCHOR_FILE} records {}",
            fields.state_root, anchor.post_state_root
        ));
    }
    Ok(fields)
}
