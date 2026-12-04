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
use n42_node::qmdb_state_root::{Gov5QmdbStateRootStore, QmdbBaseIdentity, base_file_path};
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
    /// the init. A start without a consensus snapshot adopts it through the
    /// engine's QC jump, so the node starts at `anchor_qc_view + 1` instead
    /// of view 1. Absent in records written before the rule. Kept as raw
    /// JSON (a `0x` hex string when well formed) so that a malformed value
    /// never fails the record itself: the start then only skips the seeding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_qc: Option<serde_json::Value>,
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

    /// The anchor Commit QC to seed a start with, read only when it binds to
    /// the snapshot this node holds; `Ok(None)` when there is no record or it
    /// carries no QC. `Err` gives the reason the start skips the seeding (the
    /// caller warns and starts as without the rule; it never refuses).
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
                        "the anchor QC names block {} {}, which is not P+1 = {} (child {:?}) and not in the node's canonical chain",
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

/// The QMDB store of a Profile-1 node started by CP1: the base is the tree
/// at P that `n42-init-snapshot` verified and wrote beside the branch
/// checkpoint (`branch_state_path`), and it must be labelled with this
/// chain, P, hash(P) and the state root after P that `anchor` records.
/// Blocks the node executed since then are replayed from the checkpoint's
/// WAL as on any start. (Used by the node, and by the init binary's tests.)
#[allow(dead_code)]
pub fn open_cp1_qmdb_store(
    anchor: &Cp1Anchor,
    chain_id: u64,
    genesis_hash: B256,
    branch_state_path: &Path,
    max_replay_depth: usize,
) -> eyre::Result<Gov5QmdbStateRootStore> {
    if (anchor.chain_id, anchor.genesis_hash) != (chain_id, genesis_hash) {
        return Err(eyre::eyre!(
            "{CP1_ANCHOR_FILE} is for chain {} genesis {}, this node runs chain {chain_id} genesis {genesis_hash}",
            anchor.chain_id,
            anchor.genesis_hash
        ));
    }
    let base = base_file_path(branch_state_path);
    let (tree, header) = Gov5QmdbStateRootStore::read_base_file(&base)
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
    Ok(Gov5QmdbStateRootStore::persistent_from_leaf_tree(
        anchor.pivot_hash,
        anchor.post_state_root,
        tree,
        max_replay_depth,
        branch_state_path.to_path_buf(),
    )
    .map_err(|error| eyre::eyre!("CP1 QMDB store: {error}"))?
    .with_identity(QmdbBaseIdentity {
        chain_id,
        genesis_hash,
        block_number: anchor.pivot_number,
    }))
}
