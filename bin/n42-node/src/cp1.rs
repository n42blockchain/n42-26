//! CP1: verifying a Profile-1 checkpoint bundle before a datadir is built
//! from it (n42-rs `docs/CP1_CHECKPOINT_START.md` at 2b10bfa45, sections 1-5).
//!
//! A bundle is a directory in gov5's gate-4a layout under the manifest name
//! `n42-cp1-bundle/1` (and `/2`, see [`format2`]):
//!
//! | file | content |
//! | --- | --- |
//! | `state.jsonl` | reth init-state JSONL, root line = header(P+1).stateRoot |
//! | `state.jsonl.header.rlp` | header P, raw RLP |
//! | `qmdb.bin` | FMT_03_TOMBSTONE (`N42QMDB\x03`) at (P, hash P) |
//! | `next-header.rlp` | header P+1, raw RLP |
//! | `commit-qc.bin` | `qc_len u32 ‖ QC ‖ count u16 ‖ count × (u32 len ‖ header RLP)`, headers from the QC's block down to max(P-255, 1) |
//! | `bundle.json` | the manifest; its `qmdb_next_slot` is the append position of `qmdb.bin` |
//! | `next-block.rlp` | optional: block P+1 in full, gov5's block wire (CP1 next-block amendment, draft 4) |
//!
//! Nothing in the bundle is trusted. The chain id and the genesis hash come
//! from the genesis file. Header P+1 is trusted once a Commit QC of the
//! genesis validator set (P1 has one fixed set, AM5) names it or a later
//! block that links down to it. Its state root is the root of the state
//! after P (deferred execution, depth 1); the FMT_03 tree must recompute to
//! it, and every row of the state dump must be a leaf of that tree.

use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, keccak256};
use n42_chainspec::profile1::{N42Profile, Profile1Config, Profile1Header};
use n42_consensus::{LeaderSchedule, ValidatorSet};
use n42_consensus_service::h2_finality::{H2V4AnchorVerdict, verify_h2_v4_sync_anchor};
use n42_consensus_service::profile1_header::{
    Profile1HeaderRules, Profile1SlotGrid, validate_profile1_header,
};
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_network::h2_wire::{H2QuorumCertificate, decode_h2_qc};
use n42_network::{CommitQcPayload, CommitQcRequest, check_commit_qc_reply_bounded};
use n42_twig_core::qmdb_compat::{encode_gov5_account_value, gov5_account_key, gov5_storage_key};
use n42_twig_core::qmdb_leaf_tree::{QmdbFmt03Counts, QmdbLeafTree};
use sha2::Digest as _;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

mod format2;
pub use format2::*;

/// The state JSONL.
pub const STATE: &str = "state.jsonl";
/// Header P.
pub const HEADER: &str = "state.jsonl.header.rlp";
/// The FMT_03 snapshot.
pub const QMDB: &str = "qmdb.bin";
/// Header P+1.
pub const NEXT_HEADER: &str = "next-header.rlp";
/// The `commit_qc/1` payload.
pub const COMMIT_QC: &str = "commit-qc.bin";
/// The manifest.
pub const MANIFEST: &str = "bundle.json";
/// Block P+1 in full (optional in `/1`): the bytes of the cross-client block wire,
/// `rlp([header, txs, verifiers, rewards])`.
pub const NEXT_BLOCK: &str = "next-block.rlp";
/// The first manifest format a Profile-1 reader accepts (ruling 6).
pub const FORMAT: &str = "n42-cp1-bundle/1";
/// The data files every manifest must list.
pub const DATA_FILES: [&str; 5] = [STATE, HEADER, QMDB, NEXT_HEADER, COMMIT_QC];

/// How far past P+1 the anchor QC may name a block: the bundle then carries
/// the header chain from there down to P+1.
pub const CP1_MAX_ANCHOR_DISTANCE: u64 = 256;
/// Headers below P a bundle carries at most: P-255..P-1, for `BLOCKHASH`.
pub const CP1_ANCESTORS: u64 = 255;
/// The header bound of a CP1 `commit-qc.bin`: the QC's block, at most
/// [`CP1_MAX_ANCHOR_DISTANCE`] above P, down to max(P-255, 1). The network's
/// own `commit_qc/1` bound (256) stays as it is.
pub const CP1_MAX_COMMIT_QC_HEADERS: usize = (CP1_MAX_ANCHOR_DISTANCE + 1 + CP1_ANCESTORS) as usize;

const FMT03_MAGIC: &[u8; 8] = b"N42QMDB\x03";
const FMT01_MAGIC: &[u8; 8] = b"N42QMDB\x01";
const FMT02_MAGIC: &[u8; 8] = b"N42QMDB\x02";

/// gov5's leaf for an account with no nonce, balance or code.
const EMPTY_ACCOUNT_LEAF: [u8; 1] = [0];

/// The bundle's manifest, gov5's field names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    /// [`FORMAT`] or [`FORMAT_2`].
    pub format: String,
    pub chain_id: u64,
    pub genesis_hash: B256,
    /// P.
    pub pivot_number: u64,
    /// hash(P).
    pub pivot_hash: B256,
    /// header(P+1).stateRoot.
    pub post_state_root: B256,
    /// 1 on Profile 1.
    pub deferred_depth: u64,
    /// The anchoring Commit QC's view.
    pub anchor_qc_view: u64,
    /// The block the QC names.
    pub anchor_block_number: u64,
    pub anchor_block_hash: B256,
    /// The lowest header of `commit-qc.bin`.
    pub anchor_lowest_header: u64,
    /// sha256 (hex) of the bundle's files.
    pub files_sha256: BTreeMap<String, String>,
    /// Descriptive fields, kept as read.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// The Profile-1 chain a bundle must belong to, from the genesis file only.
#[derive(Debug)]
pub struct Cp1Chain {
    pub chain_id: u64,
    /// Computed from the genesis file (the Profile-1 genesis header's hash).
    pub genesis_hash: B256,
    pub genesis_header: Profile1Header,
    pub config: Profile1Config,
    /// The genesis validator set: the set of every view on Profile 1.
    pub validators: ValidatorSet,
    pub schedule: LeaderSchedule,
}

impl Cp1Chain {
    /// The chain of a Profile-1 genesis. Refuses any other genesis: CP1 is
    /// written for a fixed validator set (section 3.4), and a pre-AM39
    /// Profile-1 genesis (`extraData` not the configDigest).
    pub fn from_genesis(genesis: &Genesis) -> eyre::Result<Self> {
        let resolved = n42_chainspec::profile1::resolve_genesis_profile(genesis)
            .map_err(|error| eyre::eyre!("genesis refused: {error}"))?;
        let Some((N42Profile::Profile1, config)) = resolved else {
            eyre::bail!(
                "a CP1 bundle starts a Profile-1 chain only; this genesis declares no n42Profile"
            );
        };
        n42_chainspec::profile1::check_profile1_start_genesis(genesis)
            .map_err(|error| eyre::eyre!("genesis refused: {error}"))?;
        if config.deferred_execution_depth != 1 {
            eyre::bail!(
                "deferred execution depth {}: CP1 is defined for depth 1",
                config.deferred_execution_depth
            );
        }
        let genesis_header = n42_chainspec::profile1::profile1_genesis_header(genesis, &config)
            .map_err(|error| eyre::eyre!("genesis refused: {error}"))?;
        let validators = ValidatorSet::try_new(&config.validator_infos(), config.fault_tolerance())
            .map_err(|error| eyre::eyre!("genesis validator set: {error}"))?;
        let schedule = LeaderSchedule::resolve_profile1(&config, None, None)
            .map_err(|error| eyre::eyre!("genesis leader schedule: {error}"))?
            .schedule;
        Ok(Self {
            chain_id: config.chain_id,
            genesis_hash: genesis_header.hash(),
            genesis_header,
            config,
            validators,
            schedule,
        })
    }

    /// The H2-v4 signing identity, `chainId ‖ G`.
    pub fn identity(&self) -> H2V4ChainIdentity {
        H2V4ChainIdentity {
            chain_id: self.chain_id,
            genesis_hash: self.genesis_hash,
        }
    }

    fn rules(&self) -> Profile1HeaderRules<'_> {
        Profile1HeaderRules {
            identity: self.identity(),
            validators: &self.validators,
            schedule: self.schedule,
            gas_limit: self.config.gas_limit,
            grid: Profile1SlotGrid::new(
                self.genesis_header.header.timestamp,
                self.config.block_interval_ms,
            ),
        }
    }
}

/// AM10 for the init binary: on a Profile-1 genesis no variable that sets a
/// consensus value may be present (`names` is the process environment).
pub fn refuse_forbidden_env<I, S>(names: I) -> eyre::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let found = n42_chainspec::profile1::profile1_forbidden_env(names);
    if !found.is_empty() {
        eyre::bail!(
            "environment sets variable(s) a Profile-1 chain refuses (J4, AM10): {}",
            found.join(", ")
        );
    }
    Ok(())
}

/// sha256 of a file, hex, streamed.
pub fn sha256_file(path: &Path) -> eyre::Result<String> {
    let mut file =
        std::fs::File::open(path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(alloy_primitives::hex::encode(hasher.finalize()))
}

/// Compares manifest fields (name, the manifest's value, the files' value);
/// the refusal names each one that differs.
fn check_fields(
    fields: &[(&str, &dyn std::fmt::Display, &dyn std::fmt::Display)],
) -> eyre::Result<()> {
    let differ: Vec<String> = fields
        .iter()
        .filter(|(_, given, found)| given.to_string() != found.to_string())
        .map(|(name, given, found)| field_differs(name, given, found))
        .collect();
    if differ.is_empty() {
        return Ok(());
    }
    Err(fields_differ(&differ))
}

fn field_differs(
    name: &str,
    given: &dyn std::fmt::Display,
    found: &dyn std::fmt::Display,
) -> String {
    format!("{name}: the manifest says {given}, the files give {found}")
}

fn fields_differ(differ: &[String]) -> eyre::Report {
    eyre::eyre!(
        "the bundle's manifest differs from its files ({}); do not start; call the coordinator",
        differ.join(", ")
    )
}

/// Section 2 and ruling 6: the manifest's format, chain, genesis and depth,
/// and the sha256 of every file it lists, which must include the five data
/// files.
pub fn check_manifest(dir: &Path, chain: &Cp1Chain) -> eyre::Result<Manifest> {
    let path = dir.join(MANIFEST);
    let bytes = std::fs::read(&path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    // The name alone decides by which rules the bundle is read.
    #[derive(serde::Deserialize)]
    struct Format {
        format: String,
    }
    let Format { format } = serde_json::from_slice(&bytes)
        .map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    match format.as_str() {
        FORMAT => {}
        FORMAT_2 => check_manifest_form(&bytes)?,
        _ => eyre::bail!(
            "bundle format {format:?}: a Profile-1 node reads only {FORMAT:?} and {FORMAT_2:?}"
        ),
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    check_fields(&[
        ("chain_id", &manifest.chain_id, &chain.chain_id),
        ("genesis_hash", &manifest.genesis_hash, &chain.genesis_hash),
    ])?;
    if manifest.deferred_depth != 1 {
        return Err(fields_differ(&[field_differs(
            "deferred_depth",
            &manifest.deferred_depth,
            &1,
        )]));
    }
    for name in DATA_FILES {
        if !manifest.files_sha256.contains_key(name) {
            eyre::bail!("bundle manifest lists no sha256 for {name}");
        }
    }
    for (name, want) in &manifest.files_sha256 {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            eyre::bail!("bundle manifest names {name:?}, not a file of the bundle");
        }
        let got = sha256_file(&dir.join(name))?;
        if !got.eq_ignore_ascii_case(want.trim_start_matches("0x")) {
            eyre::bail!("bundle file {name}: sha256 {got}, the manifest says {want}");
        }
    }
    Ok(manifest)
}

/// One Profile-1 header in its exact encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHeader {
    pub header: Profile1Header,
    pub raw: Vec<u8>,
    pub hash: B256,
}

impl RawHeader {
    /// Decodes `raw` as a Profile-1 header that re-encodes to the same bytes.
    pub fn decode(raw: Vec<u8>, what: &str) -> eyre::Result<Self> {
        let header = Profile1Header::decode(&raw)
            .map_err(|error| eyre::eyre!("{what}: not a Profile-1 header: {error}"))?;
        if header.encode() != raw {
            eyre::bail!("{what}: not the canonical Profile-1 encoding of its header");
        }
        Ok(Self {
            hash: keccak256(&raw),
            header,
            raw,
        })
    }

    pub fn number(&self) -> u64 {
        self.header.header.number
    }
}

/// What the anchor check established.
#[derive(Debug, Clone)]
pub struct VerifiedAnchor {
    /// Header P.
    pub pivot: RawHeader,
    /// Header P+1, whose state root is the state after P.
    pub next: RawHeader,
    /// Headers max(P-255, 1)..P-1, ascending.
    pub ancestors: Vec<RawHeader>,
    /// Headers P+2..=Q (Q: the anchor QC's block; empty when Q = P+1),
    /// ascending; each links to its parent and Q is certified by the anchor
    /// QC. devlog-283: the init stores them so a committed head seeded at Q
    /// is known at start; P+1 itself is stored by its import at start
    /// (`next`, next-block amendment rule 4), as before.
    pub above_next: Vec<RawHeader>,
    /// The anchor QC's view.
    pub qc_view: u64,
    /// The anchor Commit QC itself (verified above).
    pub qc: H2QuorumCertificate,
    /// The block the anchor QC names, P+1 or later.
    pub qc_block: (u64, B256),
    /// The lowest header carried.
    pub lowest: u64,
    /// The highest view of any certificate that verified: the anchor QC and
    /// every QC embedded in a carried header.
    pub q: u64,
}

impl VerifiedAnchor {
    /// The state after P.
    pub fn post_state_root(&self) -> B256 {
        self.next.header.header.state_root
    }
}

fn read_raw_header(dir: &Path, name: &str) -> eyre::Result<RawHeader> {
    let path = dir.join(name);
    let raw = std::fs::read(&path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    RawHeader::decode(raw, name)
}

fn anchor_verdict(chain: &Cp1Chain, qc: &H2QuorumCertificate) -> H2V4AnchorVerdict {
    verify_h2_v4_sync_anchor(qc, chain.identity(), &chain.validators)
}

/// Section 3: the Commit QC of `commit-qc.bin` verifies in the commit domain
/// with a zero changes hash and a quorum of the genesis set, and names P+1 or
/// a later block; the headers link from the QC's block down to max(P-255, 1)
/// (to the genesis at block 1); P is `state.jsonl.header.rlp`, P+1 is
/// `next-header.rlp`; every header above P passes the Profile-1 header rules
/// against its parent (fields, the proposer's seal, any embedded QC naming an
/// ancestor carried here). The manifest must state what was found.
pub fn check_anchor(
    dir: &Path,
    chain: &Cp1Chain,
    manifest: &Manifest,
) -> eyre::Result<VerifiedAnchor> {
    let pivot = read_raw_header(dir, HEADER)?;
    let next = read_raw_header(dir, NEXT_HEADER)?;
    let p = pivot.number();
    if p == 0 {
        eyre::bail!("a CP1 pivot is a block above genesis");
    }
    if manifest.is_format_2() && p < FORMAT_2_LOWEST_PIVOT {
        eyre::bail!(
            "the pivot is block {p}; {FORMAT_2} needs block {FORMAT_2_LOWEST_PIVOT} or later"
        );
    }
    check_fields(&[
        ("pivot_number", &manifest.pivot_number, &p),
        ("pivot_hash", &manifest.pivot_hash, &pivot.hash),
    ])?;
    if next.number() != p + 1 || next.header.header.parent_hash != pivot.hash {
        eyre::bail!(
            "{NEXT_HEADER} is block {} with parent {}, not the child of block {p} {}",
            next.number(),
            next.header.header.parent_hash,
            pivot.hash
        );
    }

    let path = dir.join(COMMIT_QC);
    let bytes = std::fs::read(&path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let payload = CommitQcPayload::decode_bounded(&bytes, CP1_MAX_COMMIT_QC_HEADERS)
        .map_err(|error| eyre::eyre!("{COMMIT_QC}: {error}"))?;
    let lowest = p.saturating_sub(CP1_ANCESTORS).max(1);
    check_blockhash_window(&payload, lowest, p)?;
    let structure = check_commit_qc_reply_bounded(
        &CommitQcRequest {
            number: lowest,
            hash: B256::ZERO,
        },
        &payload,
        CP1_MAX_COMMIT_QC_HEADERS,
    )
    .map_err(|error| eyre::eyre!("{COMMIT_QC}: {error}"))?;
    let Some(qc_block) = structure.qc_block else {
        eyre::bail!("{COMMIT_QC} carries a bare QC; CP1 needs the headers down to block {lowest}");
    };
    if qc_block.0 <= p {
        eyre::bail!(
            "the Commit QC names block {}; the state after P = {p} is certified only by a QC on block {} or later (ruling 1)",
            qc_block.0,
            p + 1
        );
    }
    if manifest.is_format_2() && qc_block.0 != p + 1 {
        eyre::bail!(
            "the Commit QC names block {}; {FORMAT_2} needs one on block {} = P+1",
            qc_block.0,
            p + 1
        );
    }
    if qc_block.0 - p > CP1_MAX_ANCHOR_DISTANCE {
        eyre::bail!(
            "the Commit QC names block {}, more than {CP1_MAX_ANCHOR_DISTANCE} blocks above P = {p}",
            qc_block.0
        );
    }
    let qc = structure.qc;
    match anchor_verdict(chain, &qc) {
        H2V4AnchorVerdict::Verified => {}
        H2V4AnchorVerdict::PrepareDomain => eyre::bail!(
            "the anchor QC (view {}) is signed in the vote domain, not the commit domain",
            qc.view
        ),
        H2V4AnchorVerdict::Invalid => eyre::bail!(
            "the anchor QC (view {}) is not a commit-domain quorum of the genesis validator set over chain {} genesis {} with a zero changes hash",
            qc.view,
            chain.chain_id,
            chain.genesis_hash
        ),
    }

    // Ascending, every header in its exact Profile-1 encoding.
    let mut headers = payload
        .headers
        .into_iter()
        .rev()
        .map(|raw| RawHeader::decode(raw, COMMIT_QC))
        .collect::<eyre::Result<Vec<_>>>()?;
    if headers.first().map(RawHeader::number) != Some(lowest) {
        eyre::bail!("{COMMIT_QC}'s lowest header is not block {lowest} = max(P-255, 1)");
    }
    if lowest == 1 && headers[0].header.header.parent_hash != chain.genesis_hash {
        eyre::bail!(
            "{COMMIT_QC}'s block 1 does not extend the genesis {}",
            chain.genesis_hash
        );
    }
    let at = |number: u64| (number - lowest) as usize;
    if headers[at(p)] != pivot {
        eyre::bail!("{COMMIT_QC}'s block {p} is not {HEADER}");
    }
    if headers[at(p + 1)] != next {
        eyre::bail!("{COMMIT_QC}'s block {} is not {NEXT_HEADER}", p + 1);
    }

    let rules = chain.rules();
    for i in at(p + 1)..headers.len() {
        let (below, above) = headers.split_at(i);
        let header = &above[0];
        let parent = &below[i - 1];
        let is_ancestor = |hash: B256| {
            below.iter().any(|h| h.hash == hash) || (lowest == 1 && hash == chain.genesis_hash)
        };
        validate_profile1_header(&header.header, &parent.header, &rules, is_ancestor).map_err(
            |error| {
                eyre::eyre!(
                    "{COMMIT_QC}: block {} {}: {error}",
                    header.number(),
                    header.hash
                )
            },
        )?;
    }

    let mut q = qc.view;
    for header in &headers {
        let Ok(extra) = header.header.extra() else {
            continue;
        };
        if extra.qc.is_empty() {
            continue;
        }
        if let Ok(embedded) = decode_h2_qc(extra.qc)
            && anchor_verdict(chain, &embedded) == H2V4AnchorVerdict::Verified
        {
            q = q.max(embedded.view);
        }
    }

    check_fields(&[
        ("anchor_qc_view", &manifest.anchor_qc_view, &qc.view),
        (
            "anchor_block_number",
            &manifest.anchor_block_number,
            &qc_block.0,
        ),
        (
            "anchor_block_hash",
            &manifest.anchor_block_hash,
            &qc_block.1,
        ),
        (
            "anchor_lowest_header",
            &manifest.anchor_lowest_header,
            &lowest,
        ),
        (
            "post_state_root",
            &manifest.post_state_root,
            &next.header.header.state_root,
        ),
    ])?;

    let above_next = headers.split_off(at(p + 2).min(headers.len()));
    headers.truncate(at(p));
    Ok(VerifiedAnchor {
        pivot,
        next,
        ancestors: headers,
        above_next,
        qc_view: qc.view,
        qc,
        qc_block,
        lowest,
        q,
    })
}

/// The headers `lowest..=p` are what BLOCKHASH in block P+1, the first block
/// the new node executes, may ask for (block 0 is the genesis of the
/// datadir). A node without one of them could not execute that block, so a
/// bundle that lacks any is refused with the counts, before its chain is
/// checked. A header that does not decode is left to that check.
fn check_blockhash_window(payload: &CommitQcPayload, lowest: u64, p: u64) -> eyre::Result<()> {
    let mut numbers = std::collections::BTreeSet::new();
    for raw in &payload.headers {
        let Ok(header) = RawHeader::decode(raw.clone(), COMMIT_QC) else {
            return Ok(());
        };
        numbers.insert(header.number());
    }
    let needed = p - lowest + 1;
    let found = numbers.range(lowest..=p).count() as u64;
    if let Some(missing) = (lowest..=p).find(|number| !numbers.contains(number)) {
        eyre::bail!(
            "{COMMIT_QC} holds {found} of the {needed} headers {lowest}..={p} that BLOCKHASH in block {} may ask for (block {missing} is missing)",
            p + 1
        );
    }
    Ok(())
}

/// Section 4.1 and 5: `qmdb.bin` is FMT_03_TOMBSTONE (FMT_01 and FMT_02 are
/// refused), labelled with this chain, P and hash(P), and its recomputed root
/// is `root` (header(P+1).stateRoot).
pub fn check_qmdb(
    path: &Path,
    chain: &Cp1Chain,
    pivot: (u64, B256),
    root: B256,
) -> eyre::Result<(QmdbLeafTree, QmdbFmt03Counts)> {
    let file =
        std::fs::File::open(path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let magic = reader
        .fill_buf()
        .map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let magic = magic.get(..8).unwrap_or(magic);
    if magic == FMT01_MAGIC {
        eyre::bail!(
            "{QMDB} is FMT_01_V1 (N42QMDB\\x01): refused on Profile 1 (P5); CP1 takes FMT_03_TOMBSTONE only"
        );
    }
    if magic == FMT02_MAGIC {
        eyre::bail!(
            "{QMDB} is FMT_02_LEAF_FORM (N42QMDB\\x02): gov5-internal, refused by CP1 (ruling 2)"
        );
    }
    if magic != FMT03_MAGIC {
        eyre::bail!("{QMDB} is not an FMT_03_TOMBSTONE (N42QMDB\\x03) snapshot");
    }
    let (tree, header, counts) =
        QmdbLeafTree::read_fmt03(reader).map_err(|error| eyre::eyre!("{QMDB}: {error}"))?;
    if (header.chain_id, B256::from(header.genesis_hash)) != (chain.chain_id, chain.genesis_hash) {
        eyre::bail!(
            "{QMDB} is labelled chain {} genesis {}, the genesis file is chain {} genesis {}",
            header.chain_id,
            B256::from(header.genesis_hash),
            chain.chain_id,
            chain.genesis_hash
        );
    }
    let at = (header.block_number, B256::from(header.block_hash));
    if at != pivot {
        eyre::bail!(
            "{QMDB} is at block {} {}, the pivot is {} {}",
            at.0,
            at.1,
            pivot.0,
            pivot.1
        );
    }
    // read_fmt03 refused a stream whose recomputed root differs from its
    // header's; the header's must be the committed one.
    if B256::from(header.root) != root {
        eyre::bail!(
            "{QMDB}'s recomputed root {} is not header(P+1).stateRoot {root}",
            B256::from(header.root)
        );
    }
    Ok((tree, counts))
}

/// The manifest's field for the tree's append position.
pub const NEXT_SLOT: &str = "qmdb_next_slot";

/// The manifest's [`NEXT_SLOT`], which is required, equals `next_slot`, the
/// append position of the tree built from `qmdb.bin`. Both come from the same
/// exporter: this checks that its two statements agree. A tree whose last twig
/// is full and wholly dead is taken when they do.
pub fn check_next_slot(manifest: &Manifest, next_slot: u64) -> eyre::Result<()> {
    let Some(value) = manifest.extra.get(NEXT_SLOT) else {
        eyre::bail!("the manifest has no {NEXT_SLOT}");
    };
    if value.as_u64() != Some(next_slot) {
        eyre::bail!("the manifest's {NEXT_SLOT} is {value}, {QMDB} ends at slot {next_slot}");
    }
    Ok(())
}

/// One account line of the JSONL, as reth's `init-state` reads it.
#[derive(Debug, serde::Deserialize)]
pub struct DumpLine {
    pub address: Address,
    #[serde(flatten)]
    pub account: GenesisAccount,
}

#[derive(Debug, serde::Deserialize)]
struct RootLine {
    root: B256,
}

/// How many storage entries an account line writes out. [`DumpLine`] keeps
/// one value per slot, so a slot named twice, in one spelling or two, shows
/// only as fewer slots than entries.
#[derive(Debug, serde::Deserialize)]
struct StorageEntries {
    #[serde(default, deserialize_with = "present")]
    storage: Option<Option<SlotScan>>,
}

/// Tells `null` from a missing key.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<SlotScan>>, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Some)
}

/// The entries of a storage object, and the first of them whose key or value
/// is not `0x` and 64 hex digits.
#[derive(Debug, Default)]
struct SlotScan {
    entries: usize,
    other_key: Option<String>,
    other_value: Option<String>,
}

impl<'de> serde::Deserialize<'de> for SlotScan {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Count;
        impl<'de> serde::de::Visitor<'de> for Count {
            type Value = SlotScan;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a storage object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<SlotScan, A::Error> {
                let mut scan = SlotScan::default();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    scan.entries += 1;
                    if scan.other_key.is_none() && !is_hex(&key, 64) {
                        scan.other_key = Some(key);
                    }
                    if scan.other_value.is_none() && !is_hex(&value, 64) {
                        scan.other_value = Some(value);
                    }
                }
                Ok(scan)
            }
        }
        deserializer.deserialize_map(Count)
    }
}

/// Whose rules the rows of a dump follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DumpForm {
    /// The dump of a gov5 head, outside a bundle.
    Gov5Head,
    /// `/1`: a slot key is `0x` and 64 hex digits.
    Bundle1,
    /// `/2`: every line and every value has its one form.
    Bundle2,
}

impl Manifest {
    pub fn dump_form(&self) -> DumpForm {
        if self.is_format_2() {
            DumpForm::Bundle2
        } else {
            DumpForm::Bundle1
        }
    }
}

/// Refuses an account line that names a storage slot twice: which of the
/// two values is meant is not defined, and parsing keeps only one of them.
/// Then the form of the slots, as `form` asks.
fn check_slots(line: &str, parsed: &DumpLine, form: DumpForm) -> eyre::Result<()> {
    let storage = parsed.account.storage.as_ref();
    let entries: StorageEntries = serde_json::from_str(line)?;
    let scan = match entries.storage {
        Some(Some(scan)) => scan,
        Some(None) if form == DumpForm::Bundle2 => {
            eyre::bail!("account {}: storage is null", parsed.address)
        }
        _ => SlotScan::default(),
    };
    let slots = storage.map_or(0, BTreeMap::len);
    if scan.entries != slots {
        eyre::bail!(
            "account {} names a storage slot twice: {} entries for {slots} slots",
            parsed.address,
            scan.entries
        );
    }
    if form == DumpForm::Gov5Head {
        return Ok(());
    }
    if let Some(key) = scan.other_key {
        eyre::bail!(
            "account {}: the slot {key:?} is not 0x and 64 hex digits",
            parsed.address
        );
    }
    if form == DumpForm::Bundle2 {
        if let Some(value) = scan.other_value {
            eyre::bail!(
                "account {}: the slot value {value:?} is not 0x and 64 hex digits",
                parsed.address
            );
        }
        if let Some((slot, _)) = storage.into_iter().flatten().find(|(_, v)| v.is_zero()) {
            eyre::bail!(
                "account {}: the slot {slot} has the value 0",
                parsed.address
            );
        }
    }
    Ok(())
}

/// What [`DumpCheck::finish`] counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpCounts {
    pub accounts: u64,
    pub slots: u64,
    /// Live empty-account leaves (`[0]`), with a dump row or without. The
    /// manifest's `retained_empty` is [`Self::empty_without_row`].
    pub empty_leaves: u64,
    /// Of those, the ones with a dump row (all of them in an accepted dump).
    pub empty_rows: u64,
    /// Of those rows, the ones with at least one slot.
    pub empty_rows_with_storage: u64,
}

impl DumpCounts {
    /// Empty-account leaves without a dump row: 0 when accepted.
    pub const fn empty_without_row(&self) -> u64 {
        self.empty_leaves - self.empty_rows
    }
}

/// Section 4.3: each dump row authenticated against the rebuilt tree.
pub struct DumpCheck<'a> {
    tree: &'a QmdbLeafTree,
    last: Option<Address>,
    /// Leaves the rows matched.
    matched: u64,
    /// Rows that were empty accounts (leaf `[0]`).
    empty_rows: u64,
    empty_rows_with_storage: u64,
    pub accounts: u64,
    pub slots: u64,
}

impl<'a> DumpCheck<'a> {
    pub const fn new(tree: &'a QmdbLeafTree) -> Self {
        Self {
            tree,
            last: None,
            matched: 0,
            empty_rows: 0,
            empty_rows_with_storage: 0,
            accounts: 0,
            slots: 0,
        }
    }

    /// One row: the account leaf is `encode_gov5_account_value(nonce,
    /// balance, keccak(code))`, every non-zero slot is the tree's leaf, a
    /// zero slot has none, addresses strictly ascend.
    pub fn row(&mut self, address: &Address, account: &GenesisAccount) -> eyre::Result<()> {
        if self.last.is_some_and(|last| last >= *address) {
            eyre::bail!(
                "state dump rows must be in strictly ascending address order: {address} after {:?}",
                self.last
            );
        }
        self.last = Some(*address);
        let code_hash = account
            .code
            .as_ref()
            .map_or(alloy_primitives::KECCAK256_EMPTY, keccak256);
        let leaf = encode_gov5_account_value(
            account.nonce.unwrap_or_default(),
            &account.balance.to_be_bytes::<32>(),
            &code_hash.0,
        );
        if self.tree.get(&gov5_account_key(&address.0.0)) != Some(leaf.as_slice()) {
            eyre::bail!("account {address} is not authenticated by the QMDB root");
        }
        self.matched += 1;
        self.accounts += 1;
        let slots_before = self.slots;
        for (slot, value) in account.storage.iter().flatten() {
            let committed = self.tree.get(&gov5_storage_key(&address.0.0, &slot.0));
            let expected = (*value != B256::ZERO).then_some(value.as_slice());
            if committed != expected {
                eyre::bail!("storage {address} {slot} is not authenticated by the QMDB root");
            }
            self.matched += u64::from(expected.is_some());
            self.slots += u64::from(expected.is_some());
        }
        if leaf == EMPTY_ACCOUNT_LEAF {
            self.empty_rows += 1;
            self.empty_rows_with_storage += u64::from(self.slots > slots_before);
        }
        Ok(())
    }

    /// Coverage: every live leaf was a row, but for the EIP-161 empty
    /// accounts QMDB keeps (leaf `[0]`) and reth's plain state drops; a row
    /// for one is accepted. Then a retained empty account without a row
    /// refuses the bundle: the plain state does not carry it, and a client
    /// deletes its leaf only when the account is created in a block and ends
    /// empty, so clients may compute different roots when one is touched.
    /// One with a row is carried as an empty account. (An empty account with
    /// storage is not reachable on Profile 1: the genesis refuses one, rule
    /// A7, and gov5's export fails on one.)
    pub fn finish(self) -> eyre::Result<DumpCounts> {
        let empty_leaves = self
            .tree
            .live_values()
            .filter(|(_, value)| *value == EMPTY_ACCOUNT_LEAF)
            .count() as u64;
        let live = self.tree.len() as u64;
        if self.empty_rows > empty_leaves || self.matched != live - empty_leaves + self.empty_rows {
            eyre::bail!(
                "the state dump does not cover the QMDB state: {} rows matched for {live} live keys ({empty_leaves} empty accounts)",
                self.matched
            );
        }
        let without_row = empty_leaves - self.empty_rows;
        if without_row > 0 {
            eyre::bail!(
                "the snapshot holds {without_row} empty-account leaves that the plain state does not carry; \
                 clients may compute different roots when one is touched — do not start; call the coordinator"
            );
        }
        Ok(DumpCounts {
            accounts: self.accounts,
            slots: self.slots,
            empty_leaves,
            empty_rows: self.empty_rows,
            empty_rows_with_storage: self.empty_rows_with_storage,
        })
    }
}

/// Reads `state.jsonl`: the root line must be `root`, then every account
/// row goes to `row` in file order. A row that names a storage slot twice is
/// refused, and so are rows out of strictly ascending address order: an
/// account with two rows could name a slot in each. `form` says how strict
/// the lines are; blank lines are skipped except in `/2`.
pub fn read_dump(
    path: &Path,
    root: B256,
    form: DumpForm,
    mut row: impl FnMut(DumpLine) -> eyre::Result<()>,
) -> eyre::Result<()> {
    let strict = form == DumpForm::Bundle2;
    let file =
        std::fs::File::open(path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut line = String::new();
    let mut number = 0;
    let mut last = None;
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| eyre::eyre!("{STATE}: {error}"))?;
        if read == 0 {
            break;
        }
        number += 1;
        let at = |error: eyre::Report| eyre::eyre!("{STATE} line {number}: {error}");
        if strict && !line.ends_with('\n') {
            return Err(at(eyre::eyre!("the last line does not end with a newline")));
        }
        if number == 1 {
            let dump_root: RootLine = serde_json::from_str(&line).map_err(|error| {
                eyre::eyre!("{STATE}: the first line must be {{\"root\": ...}}: {error}")
            })?;
            if strict {
                check_root_line_form(&line).map_err(at)?;
            }
            if dump_root.root != root {
                eyre::bail!(
                    "{STATE}'s root {} is not header(P+1).stateRoot {root}",
                    dump_root.root
                );
            }
            continue;
        }
        if line.trim().is_empty() {
            if strict {
                return Err(at(eyre::eyre!("the line is empty")));
            }
            continue;
        }
        if strict {
            check_row_form(&line).map_err(at)?;
        }
        let parsed: DumpLine = serde_json::from_str(&line).map_err(|error| at(error.into()))?;
        check_slots(&line, &parsed, form).map_err(at)?;
        if last.is_some_and(|last| last >= parsed.address) {
            eyre::bail!(
                "{STATE} line {number}: rows must be in strictly ascending address order: {} after {last:?}",
                parsed.address
            );
        }
        last = Some(parsed.address);
        row(parsed)?;
    }
    eyre::ensure!(number > 0, "{STATE} is empty");
    Ok(())
}

/// Section 4.3 over the whole dump.
pub fn check_dump(
    path: &Path,
    tree: &QmdbLeafTree,
    root: B256,
    form: DumpForm,
) -> eyre::Result<DumpCounts> {
    let mut check = DumpCheck::new(tree);
    read_dump(path, root, form, |line| {
        check.row(&line.address, &line.account)
    })?;
    check.finish()
}

/// The CP1 next-block amendment (draft 4, rule 2): `next-block.rlp`, when the
/// manifest lists it, is block P+1 with a body bound to header P+1. Its
/// sha256 was checked with every listed file ([`check_manifest`]); here:
/// - (a) the block's header is `next-header.rlp`, the header the anchor
///   check certified (same hash);
/// - (b) the transactions root of the body (the Ethereum transactions trie,
///   A12) is header.TxRoot;
/// - (c) the body has no ommers: the wire has no ommers slot, and the
///   anchor check already holds header.OmmersHash to zero (B3);
/// - (d) the rewards root of the body is header.WithdrawalsHash;
/// - (e) the Profile-1 body rules no root binds: an empty verifier list and
///   no fifth element.
///
/// (b), (d) and (e) are the Profile-1 block-wire decode, the one used for
/// bodies_by_range/2 and gossip. A listed file that fails any check refuses
/// the whole bundle; there is no fallback to importing without it. An
/// unlisted file is not part of the bundle and is ignored, as are other
/// unlisted files. Returns the file's bytes, `None` when it is not listed.
pub fn check_next_block(
    dir: &Path,
    manifest: &Manifest,
    anchor: &VerifiedAnchor,
) -> eyre::Result<Option<Vec<u8>>> {
    if !manifest.files_sha256.contains_key(NEXT_BLOCK) {
        return Ok(None);
    }
    let path = dir.join(NEXT_BLOCK);
    let raw = std::fs::read(&path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    check_next_block_bytes(&raw, &anchor.next)?;
    Ok(Some(raw))
}

/// Rule 2 (a)-(e) on the bytes of a next block against the certified header
/// P+1 `next`; returns the decoded block.
pub fn check_next_block_bytes(
    raw: &[u8],
    next: &RawHeader,
) -> eyre::Result<n42_network::Gov5GossipBlock> {
    check_block_bytes(raw, (NEXT_BLOCK, "P+1"), next, NEXT_HEADER)
}

/// `raw` is the block of `header` with a body bound to it, on the block wire.
fn check_block_bytes(
    raw: &[u8],
    (name, number): (&str, &str),
    header: &RawHeader,
    header_name: &str,
) -> eyre::Result<n42_network::Gov5GossipBlock> {
    let block = n42_network::decode_profile1_block_rlp(raw)
        .map_err(|error| eyre::eyre!("{name}: not block {number} with a bound body: {error}"))?;
    if block.block_hash != header.hash {
        eyre::bail!(
            "{name} is block {} {}, {header_name} is block {} {}",
            block.header.number,
            block.block_hash,
            header.number(),
            header.hash
        );
    }
    Ok(block)
}

/// A bundle every check passed on.
pub struct VerifiedBundle {
    pub manifest: Manifest,
    pub anchor: VerifiedAnchor,
    /// `next-block.rlp`, verified (rule 2), when the bundle carries it.
    pub next_block: Option<Vec<u8>>,
    pub tree: QmdbLeafTree,
    pub counts: QmdbFmt03Counts,
    pub accounts: u64,
    pub slots: u64,
    pub dump: DumpCounts,
    /// The codes of `codes.bin`, each checked (`/2`).
    pub codes: Option<u64>,
}

impl std::fmt::Debug for VerifiedBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedBundle")
            .field("pivot", &self.anchor.pivot.number())
            .field("q", &self.anchor.q)
            .finish_non_exhaustive()
    }
}

/// The export's counters in `bundle.json` that every exporter writes.
pub const MANIFEST_COUNTERS: [&str; 3] = ["accounts", "storage_slots", "qmdb_live_leaves"];

/// The flag that makes [`EMPTY_COUNTERS`] counts of the exporter.
pub const EMPTY_COUNTS_COMPLETE: &str = "empty_counts_complete";

/// Rows of empty accounts, those of them with at least one slot, and the
/// empty-account leaves without a row (0 in every accepted bundle).
pub const EMPTY_COUNTERS: [&str; 3] = [
    "empty_accounts",
    "empty_accounts_with_storage",
    "retained_empty",
];

/// Cutover gate (coordinator 2026-12-14): this init's accounts, slots (the
/// non-zero storage rows, each a leaf) and live QMDB keys must each equal
/// the manifest's counter. One of these three that the manifest lacks is
/// reported and not compared. With `empty_counts_complete: true` the
/// [`EMPTY_COUNTERS`] must all be there and equal too; without it they are
/// reported as not counted by the exporter, whatever they say. Returns one
/// line per counter.
pub fn check_manifest_counts(
    manifest: &Manifest,
    dump: &DumpCounts,
    live: u64,
) -> eyre::Result<Vec<String>> {
    let empty_counted = match manifest.extra.get(EMPTY_COUNTS_COMPLETE) {
        None => false,
        Some(value) => value.as_bool().ok_or_else(|| {
            eyre::eyre!("manifest {EMPTY_COUNTS_COMPLETE} is not a boolean: {value}")
        })?,
    };
    let always = MANIFEST_COUNTERS
        .into_iter()
        .zip([dump.accounts, dump.slots, live])
        .map(|counter| (counter, true));
    let empty = EMPTY_COUNTERS
        .into_iter()
        .zip([
            dump.empty_rows,
            dump.empty_rows_with_storage,
            dump.empty_without_row(),
        ])
        .map(|counter| (counter, empty_counted));
    let mut lines = Vec::new();
    let mut mismatches = Vec::new();
    for ((name, ours), counted) in always.chain(empty) {
        if !counted {
            lines.push(format!("{name}: {ours} (not counted by the exporter)"));
            continue;
        }
        let Some(value) = manifest.extra.get(name) else {
            if EMPTY_COUNTERS.contains(&name) {
                eyre::bail!("manifest has {EMPTY_COUNTS_COMPLETE}: true but no {name}");
            }
            lines.push(format!("{name}: {ours} (not in the manifest)"));
            continue;
        };
        let theirs = value.as_u64().ok_or_else(|| {
            eyre::eyre!("manifest counter {name} is not an unsigned integer: {value}")
        })?;
        lines.push(format!("{name}: {ours}, manifest {theirs}"));
        if theirs != ours {
            mismatches.push(field_differs(name, &theirs, &ours));
        }
    }
    if !mismatches.is_empty() {
        return Err(fields_differ(&mismatches));
    }
    Ok(lines)
}

/// Every check of sections 2-5 on the bundle in `dir`, reading only; nothing
/// is written.
pub fn verify_bundle(dir: &Path, chain: &Cp1Chain) -> eyre::Result<VerifiedBundle> {
    let manifest = check_manifest(dir, chain)?;
    let anchor = check_anchor(dir, chain, &manifest)?;
    let root = anchor.post_state_root();
    let (tree, counts) = check_qmdb(
        &dir.join(QMDB),
        chain,
        (anchor.pivot.number(), anchor.pivot.hash),
        root,
    )?;
    check_next_slot(&manifest, tree.next_slot())?;
    let next_block = check_next_block(dir, &manifest, &anchor)?;
    if manifest.is_format_2() {
        let raw = std::fs::read(dir.join(BLOCK))?;
        check_block_bytes(&raw, (BLOCK, "P"), &anchor.pivot, HEADER)?;
    }
    let dump = check_dump(&dir.join(STATE), &tree, root, manifest.dump_form())?;
    check_manifest_counts(&manifest, &dump, tree.len() as u64)?;
    let codes = if manifest.is_format_2() {
        Some(check_codes(&dir.join(CODES), &tree)?)
    } else {
        None
    };
    Ok(VerifiedBundle {
        codes,
        manifest,
        anchor,
        next_block,
        tree,
        counts,
        accounts: dump.accounts,
        slots: dump.slots,
        dump,
    })
}

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
pub(crate) mod tests;
