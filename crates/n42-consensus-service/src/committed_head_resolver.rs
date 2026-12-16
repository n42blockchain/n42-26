//! devlog-283 step 2b: the orchestrator's committed-head resolver.
//!
//! - The marker C is loaded from `committed_head.bin` and its CommitQC is
//!   verified against the validator set before it is used. Unverifiable or
//!   unreadable on a chain with blocks: every gated vote waits.
//! - Links come from headers looked up BY HASH, and a header counts only
//!   when its encoding hashes to the hash asked for. So every link on a walk
//!   is hash-bound to its child, and the walk from a block (or from C) is
//!   hash-linked to C's block hash; nothing is looked up by height.
//! - A missing header or a walk over [`MAX_WALK`] is a wait, never an allow
//!   and never a refuse. A wait resolves later when:
//!   - the missing header arrives (proposal flow, import, or a range pull,
//!     which lands headers in the same registry/store);
//!   - or C advances, which shortens the walk.

use std::path::Path;
use std::sync::Arc;

use alloy_primitives::{B256, keccak256};
use arc_swap::ArcSwap;
use n42_consensus::ValidatorSet;
use n42_consensus::committed_head::{
    ChainView, CommitAdmission, CommittedHeadResolver, Link, Marker, Verdict,
};
use n42_consensus::protocol::quorum::{ConsensusSigningProfile, verify_commit_qc_with_profile};
use n42_primitives::consensus::QuorumCertificate;

/// The longest walk a verdict takes. It covers 64 imported blocks above C
/// and a lagging member's ancestry well beyond that; past it, wait.
pub const MAX_WALK: u64 = 1024;

/// Header links from raw header encodings looked up by hash; a header is a
/// link only when its encoding hashes to the hash asked for and decodes as a
/// Profile-1 header (24 elements) or a gov5 native header.
pub struct HashBoundLinks<F> {
    load: F,
}

impl<F> HashBoundLinks<F>
where
    F: Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync,
{
    pub fn new(load: F) -> Self {
        Self { load }
    }
}

/// The links of the process-wide native header registry and its durable
/// store.
pub fn native_header_links() -> HashBoundLinks<impl Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync> {
    HashBoundLinks::new(n42_consensus::gov5_native_header_rlp)
}

impl<F> ChainView for HashBoundLinks<F>
where
    F: Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync,
{
    fn link(&self, block: B256) -> Option<Link> {
        let raw = (self.load)(&block)?;
        if keccak256(&raw) != block {
            return None;
        }
        // Profile 1 first (the cell found that the gov5 decoder refuses its
        // 24-element headers, which left C's height unknown).
        let (parent, height) = match n42_chainspec::profile1::Profile1Header::decode(&raw) {
            Ok(header) => (header.header.parent_hash, header.header.number),
            Err(_) => {
                let header = n42_consensus::Gov5NativeHeader::decode(&raw).ok()?;
                (header.header.parent_hash, header.header.number)
            }
        };
        Some(Link { parent, height })
    }
}

/// The marker as read at start: `chain_has_blocks` is whether the node's
/// chain holds any block above genesis.
pub fn load_marker(
    vote_log_path: &Path,
    validator_set: &ValidatorSet,
    profile: ConsensusSigningProfile,
    chain_has_blocks: bool,
) -> Marker {
    match crate::persistence::load_committed_head(vote_log_path) {
        Ok(Some(qc)) => verified_marker(&qc, validator_set, profile),
        Ok(None) if !chain_has_blocks => Marker::Genesis,
        Ok(None) => {
            tracing::warn!(
                target: "n42::cl::committed_head",
                "no committed-head marker on a chain with blocks: votes wait until one is seeded or a commit is seen (devlog-283)"
            );
            Marker::Unavailable
        }
        Err(error) => {
            tracing::error!(
                target: "n42::cl::committed_head",
                %error,
                "committed-head marker unreadable: votes wait until a commit is seen (devlog-283)"
            );
            Marker::Unavailable
        }
    }
}

/// `qc` as the marker when it verifies as a CommitQC of `validator_set`
/// (zero changes hash, as written at commit), else unavailable.
pub fn verified_marker(
    qc: &QuorumCertificate,
    validator_set: &ValidatorSet,
    profile: ConsensusSigningProfile,
) -> Marker {
    match verify_commit_qc_with_profile(qc, validator_set, &B256::ZERO, profile) {
        Ok(()) => Marker::Committed {
            hash: qc.block_hash,
            view: qc.view,
        },
        Err(error) => {
            tracing::error!(
                target: "n42::cl::committed_head",
                view = qc.view,
                block_hash = %qc.block_hash,
                %error,
                "committed-head marker does not verify: votes wait (devlog-283)"
            );
            Marker::Unavailable
        }
    }
}

/// The resolver: the current marker plus hash-bound links.
pub struct MarkerResolver<L> {
    marker: ArcSwap<Marker>,
    links: L,
    max_walk: u64,
    /// The identity and set embedded CommitQCs are verified against when
    /// the resolver re-seeds after start (second review, findings 1 and 5).
    reseed: Option<(n42_network::h2_v4::H2V4ChainIdentity, ValidatorSet)>,
    /// The execution store's head (height, hash). Under [`Marker::Genesis`]
    /// a store above height 0 closes Genesis at the next verdict, whatever
    /// path filled the store (delta review A: the rule does not depend on
    /// import events reaching the engine).
    store_head: Option<StoreHead>,
    /// Where a divergence is recorded so that it survives a restart.
    divergence_flag: Option<std::path::PathBuf>,
    /// Unix seconds of the last per-minute divergence ERROR.
    diverged_logged_at: std::sync::atomic::AtomicU64,
}

/// The execution store's head: `(height, hash)`, `None` when unreadable.
pub type StoreHead = Box<dyn Fn() -> Option<(u64, B256)> + Send + Sync>;

impl<L: ChainView + Send + Sync> MarkerResolver<L> {
    pub fn new(marker: Marker, links: L) -> Self {
        let resolver = Self {
            marker: ArcSwap::from_pointee(marker),
            links,
            max_walk: MAX_WALK,
            reseed: None,
            store_head: None,
            divergence_flag: None,
            diverged_logged_at: std::sync::atomic::AtomicU64::new(0),
        };
        // The gauges reflect the start marker (a start from the divergence
        // flag is Diverged from the first scrape).
        resolver.set(marker);
        resolver
    }

    /// The execution store's head, asked under [`Marker::Genesis`].
    pub fn with_store_head(mut self, store_head: StoreHead) -> Self {
        self.store_head = Some(store_head);
        self
    }

    /// The persistent divergence flag (beside the marker file).
    pub fn with_divergence_flag(mut self, path: std::path::PathBuf) -> Self {
        self.divergence_flag = Some(path);
        self
    }

    fn set(&self, marker: Marker) {
        // Writers run on the orchestrator task that owns the engine: advance
        // after the marker write, admit_commit, note_block on import/check
        // events, and the Genesis close at a verdict.
        self.marker.store(Arc::new(marker));
        metrics::gauge!("n42_committed_head_seed_unavailable").set(
            if marker == Marker::Unavailable {
                1.0
            } else {
                0.0
            },
        );
        metrics::gauge!("n42_committed_head_diverged").set(
            if matches!(marker, Marker::Diverged { .. }) {
                1.0
            } else {
                0.0
            },
        );
    }

    pub fn marker(&self) -> Marker {
        **self.marker.load()
    }
}

impl<L: ChainView + EmbeddedQcs + Send + Sync> MarkerResolver<L> {
    /// While Diverged: one ERROR a minute at the gated sites (also after a
    /// start that found the flag).
    fn log_divergence_each_minute(&self) {
        let Marker::Diverged { head, commit } = self.marker() else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = self
            .diverged_logged_at
            .load(std::sync::atomic::Ordering::Relaxed);
        if now < last.saturating_add(60)
            || self
                .diverged_logged_at
                .compare_exchange(
                    last,
                    now,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_err()
        {
            return;
        }
        tracing::error!(
            target: "n42::cl::committed_head",
            %head,
            %commit,
            flag = ?self.divergence_flag,
            "voting halted: a verified commit conflicted with the committed head; an operator \
             must investigate and remove the divergence flag (devlog-283)"
        );
    }

    /// Delta review A: Genesis is decidable only while the store holds no
    /// block above 0. A store head above 0 re-seeds from it (embedded
    /// CommitQCs) or closes Genesis to Unavailable.
    fn close_genesis_if_store_has_blocks(&self) {
        if self.marker() != Marker::Genesis {
            return;
        }
        let Some(store_head) = &self.store_head else {
            return;
        };
        // An unreadable store fails closed: Genesis is decidable only on a
        // store known to be empty (an empty store reads Some((0, hash))).
        let Some((height, hash)) = store_head() else {
            self.set(Marker::Unavailable);
            tracing::warn!(
                target: "n42::cl::committed_head",
                "the execution store head could not be read: votes wait for a verified commit \
                 (devlog-283)"
            );
            return;
        };
        if height == 0 {
            return;
        }
        if let Some((identity, set)) = &self.reseed
            && self.links.link(hash).is_some()
        {
            let mut skipped = Vec::new();
            if let Some((view, block)) =
                embedded_commit(&self.links, hash, *identity, set, &mut skipped)
            {
                self.set(Marker::Committed { hash: block, view });
                tracing::info!(
                    target: "n42::cl::committed_head",
                    %block,
                    view,
                    from = %hash,
                    "committed head found on the walk from the store head (devlog-283)"
                );
                return;
            }
        }
        self.set(Marker::Unavailable);
        tracing::warn!(
            target: "n42::cl::committed_head",
            store_head = %hash,
            height,
            "the store holds blocks above genesis and no verified commit: votes wait for one \
             (devlog-283)"
        );
    }

    /// Re-seeds from the CommitQCs embedded in headers when a block becomes
    /// known while the marker is [`Marker::Genesis`] or
    /// [`Marker::Unavailable`].
    pub fn with_reseed(
        mut self,
        identity: n42_network::h2_v4::H2V4ChainIdentity,
        validator_set: ValidatorSet,
    ) -> Self {
        self.reseed = Some((identity, validator_set));
        self
    }
}

impl<L> std::fmt::Debug for MarkerResolver<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarkerResolver")
            .field("marker", &**self.marker.load())
            .field("max_walk", &self.max_walk)
            .finish()
    }
}

impl<L: ChainView + EmbeddedQcs + Send + Sync> CommittedHeadResolver for MarkerResolver<L> {
    fn verdict(&self, block: B256, parent: Option<B256>) -> Verdict {
        self.close_genesis_if_store_has_blocks();
        self.log_divergence_each_minute();
        n42_consensus::committed_head::verdict(
            self.marker(),
            &self.links,
            block,
            parent,
            self.max_walk,
        )
    }

    fn child_verdict(&self, parent: B256) -> Verdict {
        self.close_genesis_if_store_has_blocks();
        self.log_divergence_each_minute();
        n42_consensus::committed_head::child_verdict(
            self.marker(),
            &self.links,
            parent,
            self.max_walk,
        )
    }

    /// Before the marker is written for a verified commit: does it extend C
    /// (design point 3)?
    ///
    /// - Extends (or no C yet): the marker is written, then [`Self::advance`].
    /// - Conflict (another block at C's height, or not C's descendant):
    ///   divergence evidence. The persistent flag is written first (both
    ///   hashes, heights, views and the CommitQC); the marker is NOT
    ///   overwritten, so C stays; the resolver turns [`Marker::Diverged`].
    ///   A start that finds the flag comes up Diverged until an operator
    ///   removes it (delta review B).
    /// - Undecidable (links missing): the quorum-verified commit is taken,
    ///   logged at ERROR and counted; it is not routine.
    fn admit_commit(&self, qc: &QuorumCertificate) -> CommitAdmission {
        let current = self.marker();
        let head = match current {
            Marker::Diverged { .. } => return CommitAdmission::Conflict,
            Marker::Committed { view: at, .. } if at >= qc.view => {
                return CommitAdmission::Extends;
            }
            Marker::Committed { hash, .. } => hash,
            Marker::Genesis | Marker::Unavailable => return CommitAdmission::Extends,
        };
        let height = |hash| self.links.link(hash).map(|link| link.height);
        match n42_consensus::committed_head::verdict(
            current,
            &self.links,
            qc.block_hash,
            None,
            self.max_walk,
        ) {
            Verdict::Allow => CommitAdmission::Extends,
            Verdict::Refuse(reason) => {
                let flag = DivergenceFlag {
                    head,
                    head_height: height(head),
                    head_view: match current {
                        Marker::Committed { view, .. } => view,
                        _ => 0,
                    },
                    commit: qc.block_hash,
                    commit_height: height(qc.block_hash),
                    commit_view: qc.view,
                    reason: Verdict::Refuse(reason).label().to_string(),
                    commit_qc_bincode_hex: bincode::serialize(qc)
                        .map(hex::encode)
                        .unwrap_or_default(),
                };
                let written = self
                    .divergence_flag
                    .as_deref()
                    .map(|path| write_divergence_flag(path, &flag));
                self.set(Marker::Diverged {
                    head,
                    commit: qc.block_hash,
                });
                tracing::error!(
                    target: "n42::cl::committed_head",
                    %head,
                    head_height = ?flag.head_height,
                    head_view = flag.head_view,
                    commit = %qc.block_hash,
                    commit_height = ?flag.commit_height,
                    commit_view = qc.view,
                    reason = flag.reason,
                    flag = ?self.divergence_flag,
                    flag_written = ?written.as_ref().map(|r| r.as_ref().map_err(|e| e.to_string())),
                    "a verified commit does not extend the committed head: divergence \
                     evidence; the marker is kept and this node refuses every vote and \
                     proposal until an operator removes the divergence flag (devlog-283 \
                     point 3)"
                );
                CommitAdmission::Conflict
            }
            Verdict::Wait(reason) => {
                metrics::counter!("n42_committed_head_undecidable_commits_total").increment(1);
                tracing::error!(
                    target: "n42::cl::committed_head",
                    %head,
                    head_height = ?height(head),
                    commit = %qc.block_hash,
                    commit_height = ?height(qc.block_hash),
                    commit_view = qc.view,
                    reason = Verdict::Wait(reason).label(),
                    "commit taken as the committed head without the links to check that it \
                     extends the previous one (undecidable; not routine)"
                );
                CommitAdmission::Undecidable
            }
        }
    }

    /// C advanced to a block this node committed: [`Self::admit_commit`]
    /// admitted it and the marker was written. Monotone by view; Diverged
    /// stays.
    fn advance(&self, hash: B256, view: u64) {
        match self.marker() {
            Marker::Diverged { .. } => {}
            Marker::Committed { view: at, .. } if at >= view => {}
            _ => self.set(Marker::Committed { hash, view }),
        }
    }

    /// Second review, findings 1 and 5: with no verified C, a newly known
    /// block is a chance to find one on the walk down from it. A Genesis
    /// marker closes once a block above height 1 is known (from then on
    /// only a verified commit opens voting).
    fn note_block(&self, hash: B256) {
        let marker = self.marker();
        if !matches!(marker, Marker::Genesis | Marker::Unavailable) {
            return;
        }
        let Some(link) = self.links.link(hash) else {
            return;
        };
        if marker == Marker::Genesis && link.height < 2 {
            return;
        }
        if let Some((identity, set)) = &self.reseed {
            let mut skipped = Vec::new();
            if let Some((view, block)) =
                embedded_commit(&self.links, hash, *identity, set, &mut skipped)
            {
                self.set(Marker::Committed { hash: block, view });
                tracing::info!(
                    target: "n42::cl::committed_head",
                    %block,
                    view,
                    from = %hash,
                    "committed head found on the walk from a new block (devlog-283)"
                );
                return;
            }
        }
        if marker == Marker::Genesis {
            self.set(Marker::Unavailable);
            tracing::warn!(
                target: "n42::cl::committed_head",
                block = %hash,
                height = link.height,
                "a block above height 1 is known and no verified commit: votes wait for one \
                 (devlog-283)"
            );
        }
    }
}

/// The divergence flag file beside the marker (delta review B).
pub const DIVERGENCE_FLAG_FILE: &str = "committed_head.DIVERGED.json";

/// What the divergence flag records.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DivergenceFlag {
    pub head: B256,
    pub head_height: Option<u64>,
    pub head_view: u64,
    pub commit: B256,
    pub commit_height: Option<u64>,
    pub commit_view: u64,
    pub reason: String,
    pub commit_qc_bincode_hex: String,
}

/// Writes the flag durably (temp file, fsync, rename, directory fsync).
pub fn write_divergence_flag(path: &std::path::Path, flag: &DivergenceFlag) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(flag).map_err(std::io::Error::other)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// The marker a start takes from the flag: `None` without a flag; a flag
/// that cannot be read or parsed still halts (`B256::ZERO` hashes).
pub fn load_divergence_flag(path: &std::path::Path) -> Option<(Marker, Option<DivergenceFlag>)> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some((
                Marker::Diverged {
                    head: B256::ZERO,
                    commit: B256::ZERO,
                },
                None,
            ));
        }
    };
    match serde_json::from_slice::<DivergenceFlag>(&bytes) {
        Ok(flag) => Some((
            Marker::Diverged {
                head: flag.head,
                commit: flag.commit,
            },
            Some(flag),
        )),
        Err(_) => Some((
            Marker::Diverged {
                head: B256::ZERO,
                commit: B256::ZERO,
            },
            None,
        )),
    }
}

/// devlog-283 step 2c: where a seeded C came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedSource {
    Marker,
    SnapshotCommit,
    CommitDomainLock,
    Cp1Anchor,
    EmbeddedHeaderQc,
}

impl SeedSource {
    pub fn label(self) -> &'static str {
        match self {
            SeedSource::Marker => "marker",
            SeedSource::SnapshotCommit => "snapshot_last_committed_qc",
            SeedSource::CommitDomainLock => "locked_qc_commit_domain",
            SeedSource::Cp1Anchor => "cp1_anchor_qc",
            SeedSource::EmbeddedHeaderQc => "embedded_header_qc",
        }
    }
}

/// The certificate a stored Profile-1 header embeds (B1), read through a
/// hash-bound lookup; `None` when the header is unknown or carries none.
pub trait EmbeddedQcs {
    fn embedded_qc(&self, block: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate>;
}

impl<F> EmbeddedQcs for HashBoundLinks<F>
where
    F: Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync,
{
    fn embedded_qc(&self, block: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate> {
        let raw = (self.load)(&block)?;
        if keccak256(&raw) != block {
            return None;
        }
        let header = n42_chainspec::profile1::Profile1Header::decode(&raw).ok()?;
        if header.header.number == 0 {
            return None;
        }
        let extra = header.extra().ok()?;
        if extra.qc.is_empty() {
            return None;
        }
        n42_network::h2_wire::decode_h2_qc(extra.qc).ok()
    }
}

/// What a start knows before C is seeded. Every certificate is unverified
/// here; [`seed_marker`] verifies each one.
#[derive(Debug, Default)]
pub struct SeedInputs {
    /// `committed_head.bin`: `Err` when unreadable.
    pub marker: Option<Result<QuorumCertificate, String>>,
    /// The consensus snapshot's `last_committed_qc`.
    pub snapshot_commit: Option<QuorumCertificate>,
    /// `locked_qc.bin`; counts only when it verifies in the commit domain.
    pub lock: Option<QuorumCertificate>,
    /// The CP1 anchor Commit QC bound to this datadir.
    pub cp1_anchor: Option<QuorumCertificate>,
    /// The stored head, where the embedded-QC walk starts.
    pub head: Option<B256>,
    /// Whether the chain holds any block above genesis.
    pub chain_has_blocks: bool,
}

/// The seeded marker, where it came from, and the candidates skipped.
#[derive(Debug, PartialEq, Eq)]
pub struct Seed {
    pub marker: Marker,
    pub source: Option<SeedSource>,
    pub skipped: Vec<(SeedSource, String)>,
}

/// The highest commit-domain-verified CommitQC embedded in a header on the
/// hash-linked walk down from `head` (at most [`MAX_WALK`] headers) whose
/// certified block is itself on that walk: `(view, certified block)`, never
/// the header carrying it. Lower ones cost no BLS work.
fn embedded_commit<C: ChainView + EmbeddedQcs + ?Sized>(
    chain: &C,
    head: B256,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
    skipped: &mut Vec<(SeedSource, String)>,
) -> Option<(u64, B256)> {
    let mut on_walk = std::collections::HashSet::new();
    let mut carried = Vec::new();
    let mut block = head;
    for _ in 0..=MAX_WALK {
        let Some(link) = chain.link(block) else { break };
        on_walk.insert(block);
        if let Some(qc) = chain.embedded_qc(block) {
            carried.push(qc);
        }
        if link.height == 0 {
            break;
        }
        block = link.parent;
    }
    carried.sort_by_key(|qc| std::cmp::Reverse(qc.view));
    for qc in carried {
        if !on_walk.contains(&qc.block_hash) {
            continue;
        }
        match crate::h2_finality::verify_h2_v4_sync_anchor(&qc, identity, validator_set) {
            crate::h2_finality::H2V4AnchorVerdict::Verified => {
                return Some((qc.view, qc.block_hash));
            }
            verdict => skipped.push((SeedSource::EmbeddedHeaderQc, format!("{verdict:?}"))),
        }
    }
    None
}

/// devlog-283 step 2c: C at start, read-only (the marker file is written by
/// the first commit of this run, never by the seed).
///
/// C is the highest candidate that verifies as a CommitQC: commit domain,
/// zero changes hash, a quorum of `validator_set` (Profile 1: the genesis
/// set). Candidates: the marker, the snapshot's last CommitQC, the lock
/// (only in the commit domain: a Round-1 lock never stands in), the CP1
/// anchor, and the QCs embedded in headers on the hash-linked walk down from
/// the stored head (at most [`MAX_WALK`] headers). An embedded QC counts
/// only when the block it certifies is itself on that walk, and C is then
/// that certified block, never the header carrying it. No candidate on a
/// chain with blocks: unavailable (votes wait), with an ERROR line.
pub fn seed_marker<C: ChainView + EmbeddedQcs>(
    inputs: &SeedInputs,
    chain: &C,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
) -> Seed {
    let profile = ConsensusSigningProfile::H2V4(identity);
    let mut best: Option<(u64, B256, SeedSource)> = None;
    let mut skipped = Vec::new();
    let mut offer = |source: SeedSource, view: u64, block: B256| {
        if best.is_none_or(|(at, _, _)| view > at) {
            best = Some((view, block, source));
        }
    };
    let mut check = |source: SeedSource, qc: &QuorumCertificate, skipped: &mut Vec<_>| {
        match verify_commit_qc_with_profile(qc, validator_set, &B256::ZERO, profile) {
            Ok(()) => offer(source, qc.view, qc.block_hash),
            Err(error) => skipped.push((source, error.to_string())),
        }
    };
    match &inputs.marker {
        Some(Ok(qc)) => check(SeedSource::Marker, qc, &mut skipped),
        Some(Err(error)) => skipped.push((SeedSource::Marker, error.clone())),
        None => {}
    }
    for (source, qc) in [
        (SeedSource::SnapshotCommit, &inputs.snapshot_commit),
        (SeedSource::CommitDomainLock, &inputs.lock),
        (SeedSource::Cp1Anchor, &inputs.cp1_anchor),
    ] {
        if let Some(qc) = qc {
            check(source, qc, &mut skipped);
        }
    }
    if let Some(head) = inputs.head
        && let Some((view, block)) =
            embedded_commit(chain, head, identity, validator_set, &mut skipped)
    {
        offer(SeedSource::EmbeddedHeaderQc, view, block);
    }
    let seed = match best {
        Some((view, hash, source)) => Seed {
            marker: Marker::Committed { hash, view },
            source: Some(source),
            skipped,
        },
        None if !inputs.chain_has_blocks => Seed {
            marker: Marker::Genesis,
            source: None,
            skipped,
        },
        None => Seed {
            marker: Marker::Unavailable,
            source: None,
            skipped,
        },
    };
    metrics::gauge!("n42_committed_head_seed_unavailable").set(
        if seed.marker == Marker::Unavailable {
            1.0
        } else {
            0.0
        },
    );
    match (&seed.marker, seed.source) {
        (Marker::Committed { hash, view }, Some(source)) => tracing::info!(
            target: "n42::cl::committed_head",
            %hash,
            view,
            source = source.label(),
            skipped = seed.skipped.len(),
            "committed head seeded at start (devlog-283)"
        ),
        (Marker::Unavailable, _) => tracing::error!(
            target: "n42::cl::committed_head",
            skipped = ?seed.skipped,
            "no verified committed head on a chain with blocks: every vote and proposal waits until a commit is seen (devlog-283)"
        ),
        _ => {}
    }
    seed
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use n42_consensus::committed_head::{Refuse, Wait};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A header store keyed by whatever hash the writer chose (an
    /// unverified import could write any bytes under any key).
    #[derive(Default)]
    struct Store(Mutex<HashMap<B256, Arc<[u8]>>>);

    impl Store {
        fn put(&self, key: B256, raw: Vec<u8>) {
            self.0.lock().unwrap().insert(key, Arc::from(raw));
        }
        fn remove(&self, key: &B256) -> Option<Arc<[u8]>> {
            self.0.lock().unwrap().remove(key)
        }
    }

    fn encode(parent: B256, number: u64, salt: u64) -> Vec<u8> {
        n42_consensus::Gov5NativeHeader::from_header(Header {
            parent_hash: parent,
            number,
            timestamp: salt,
            ..Default::default()
        })
        .encode()
    }

    /// A chain of `n` headers above a genesis parent; returns their hashes
    /// (index = height).
    fn build(store: &Store, n: u64, salt: u64) -> Vec<B256> {
        let mut hashes = vec![B256::ZERO];
        for height in 1..=n {
            let raw = encode(hashes[height as usize - 1], height, salt);
            let hash = keccak256(&raw);
            store.put(hash, raw);
            hashes.push(hash);
        }
        hashes
    }

    fn resolver(
        store: Arc<Store>,
        marker: Marker,
    ) -> MarkerResolver<impl ChainView + EmbeddedQcs + Send + Sync> {
        MarkerResolver::new(
            marker,
            HashBoundLinks::new(move |hash: &B256| store.0.lock().unwrap().get(hash).cloned()),
        )
    }

    fn at(hashes: &[B256], height: usize) -> Marker {
        Marker::Committed {
            hash: hashes[height],
            view: height as u64,
        }
    }

    /// Coordinator condition (2): a header stored under a hash it does not
    /// hash to is not a link, so a forged ancestry written into the store
    /// cannot make a fork pass, and C's own height cannot be faked.
    #[test]
    fn links_are_hash_bound_to_the_hash_asked_for() {
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let fork = build(&store, 12, 2);
        let resolver = resolver(store.clone(), at(&main, 8));
        assert_eq!(resolver.verdict(main[12], None), Verdict::Allow);
        assert_eq!(
            resolver.verdict(fork[12], None),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );
        // Overwrite the fork's height-9 entry with a header claiming C as
        // its parent: the bytes do not hash to that key, so the link is
        // missing and the fork waits; it never becomes an allow.
        store.put(fork[9], encode(main[8], 9, 3));
        assert_eq!(
            resolver.verdict(fork[12], None),
            Verdict::Wait(Wait::MissingLink)
        );
        // C's own header replaced by one at another height: C's height is
        // unknown, so everything waits.
        store.put(main[8], encode(main[7], 3, 1));
        assert_eq!(
            resolver.verdict(main[12], None),
            Verdict::Wait(Wait::HeadUnknown)
        );
    }

    /// Coordinator condition (1): a missing header or a walk past the bound
    /// waits; the wait resolves when the header arrives (a range pull) or C
    /// advances.
    #[test]
    fn missing_headers_and_long_walks_wait_and_resolve_later() {
        let store = Arc::new(Store::default());
        let main = build(&store, MAX_WALK + 40, 1);
        let resolver = resolver(store.clone(), at(&main, 10));
        let raw = store.remove(&main[20]).unwrap();
        assert_eq!(
            resolver.verdict(main[30], None),
            Verdict::Wait(Wait::MissingLink)
        );
        store.put(main[20], raw.to_vec());
        assert_eq!(resolver.verdict(main[30], None), Verdict::Allow);

        let top = main.len() - 1;
        assert_eq!(
            resolver.verdict(main[top], None),
            Verdict::Wait(Wait::WalkTooLong)
        );
        resolver.advance(main[40], 40);
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
    }

    /// Delta review (4a): a commit whose relation to C cannot be decided
    /// (links missing) is taken, but as Undecidable (ERROR and counter).
    #[test]
    fn an_undecidable_commit_is_taken_and_reported() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, at(&main, 10));
        let unknown = B256::repeat_byte(0x77);
        assert_eq!(
            resolver.admit_commit(&commit_qc(30, unknown)),
            CommitAdmission::Undecidable
        );
        assert_eq!(
            resolver.admit_commit(&commit_qc(31, main[15])),
            CommitAdmission::Extends
        );
    }

    /// Follow-up to the approval of f6925084: under Genesis, an unreadable
    /// store head fails closed (Unavailable); an empty store keeps Genesis.
    #[test]
    fn an_unreadable_store_head_closes_genesis() {
        let store = Arc::new(Store::default());
        let main = build(&store, 3, 1);
        let empty = resolver(store.clone(), Marker::Genesis)
            .with_store_head(Box::new(|| Some((0, B256::repeat_byte(0x42)))));
        assert_eq!(empty.verdict(main[1], None), Verdict::Allow);
        assert_eq!(empty.marker(), Marker::Genesis);
        let unreadable = resolver(store, Marker::Genesis).with_store_head(Box::new(|| None));
        assert_eq!(
            unreadable.verdict(main[1], None),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
        assert_eq!(unreadable.marker(), Marker::Unavailable);
    }

    #[test]
    fn the_marker_only_moves_up() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, Marker::Unavailable);
        assert_eq!(
            resolver.verdict(main[5], None),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
        resolver.advance(main[10], 10);
        resolver.advance(main[7], 7);
        assert_eq!(resolver.marker(), at(&main, 10));
        assert_eq!(resolver.verdict(main[5], None), Verdict::Allow);
    }

    fn identity() -> n42_network::h2_v4::H2V4ChainIdentity {
        n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x43),
        }
    }

    fn key(i: u8) -> n42_primitives::BlsSecretKey {
        n42_primitives::BlsSecretKey::key_gen(&[i + 1; 32]).unwrap()
    }

    fn set() -> ValidatorSet {
        let validators: Vec<_> = (0..4u8)
            .map(|i| n42_chainspec::ValidatorInfo {
                address: alloy_primitives::Address::with_last_byte(i),
                bls_public_key: key(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&validators, 1)
    }

    /// A CommitQC (H2-v4 Commit domain, zero changes hash) by members 1..4.
    fn commit_qc(view: u64, block: B256) -> QuorumCertificate {
        let message = n42_primitives::consensus::h2_v4_commit_signing_message(
            identity(),
            view,
            block,
            B256::ZERO,
        );
        let signatures: Vec<_> = (1..4).map(|i| key(i).sign_h2_v4(&message)).collect();
        let refs: Vec<_> = signatures.iter().collect();
        QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
            signers: (0..4).map(|i| i != 0).collect(),
        }
    }

    #[test]
    fn a_marker_that_does_not_verify_is_unavailable() {
        let set = set();
        let profile = ConsensusSigningProfile::H2V4(identity());
        let block = B256::repeat_byte(0x42);
        let mut qc = commit_qc(9, block);
        assert_eq!(
            verified_marker(&qc, &set, profile),
            Marker::Committed {
                hash: block,
                view: 9
            }
        );
        qc.block_hash = B256::repeat_byte(0x43);
        assert_eq!(verified_marker(&qc, &set, profile), Marker::Unavailable);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(load_marker(&path, &set, profile, false), Marker::Genesis);
        assert_eq!(load_marker(&path, &set, profile, true), Marker::Unavailable);
        std::fs::write(
            crate::persistence::committed_head_path(&path),
            crate::persistence::encode_committed_head(&commit_qc(9, block)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, true),
            Marker::Committed {
                hash: block,
                view: 9
            }
        );
        std::fs::write(crate::persistence::committed_head_path(&path), b"N42C junk").unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, false),
            Marker::Unavailable
        );
    }

    // ---- step 2c: seeding ----

    fn vote_domain_qc(view: u64, block: B256) -> QuorumCertificate {
        let message =
            n42_primitives::consensus::h2_v4_vote_signing_message(identity(), view, block);
        let signatures: Vec<_> = (1..4).map(|i| key(i).sign_h2_v4(&message)).collect();
        let refs: Vec<_> = signatures.iter().collect();
        QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
            signers: (0..4).map(|i| i != 0).collect(),
        }
    }

    /// The wire form of a commit-domain QC by members 1..4.
    fn h2_commit_qc(view: u64, block: B256) -> n42_network::h2_wire::H2QuorumCertificate {
        let qc = commit_qc(view, block);
        n42_network::h2_wire::H2QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: qc.aggregate_signature.to_bytes().to_vec(),
            signers_bitmap: vec![4, 0, 0b1110],
        }
    }

    type Loader = Box<dyn Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync>;

    /// Hash-bound links plus the QCs headers embed (by carrying block).
    struct SeedChain {
        links: HashBoundLinks<Loader>,
        embedded: HashMap<B256, n42_network::h2_wire::H2QuorumCertificate>,
    }

    impl ChainView for SeedChain {
        fn link(&self, block: B256) -> Option<Link> {
            self.links.link(block)
        }
    }

    impl EmbeddedQcs for SeedChain {
        fn embedded_qc(&self, block: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate> {
            self.embedded.get(&block).cloned()
        }
    }

    fn seed_chain(store: Arc<Store>) -> SeedChain {
        SeedChain {
            links: HashBoundLinks::new(Box::new(move |hash: &B256| {
                store.0.lock().unwrap().get(hash).cloned()
            })),
            embedded: HashMap::new(),
        }
    }

    fn seed(inputs: &SeedInputs, chain: &SeedChain) -> Seed {
        seed_marker(inputs, chain, identity(), &set())
    }

    /// Coordinator condition (1): a Round-1 (vote-domain) lock never stands
    /// in for C; with no other source the result is wait, else the next.
    #[test]
    fn a_vote_domain_lock_never_stands_in_for_c() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let mut chain = seed_chain(store);
        let inputs = SeedInputs {
            lock: Some(vote_domain_qc(19, main[19])),
            head: Some(main[20]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, Marker::Unavailable);
        assert_eq!(got.skipped[0].0, SeedSource::CommitDomainLock);

        chain.embedded.insert(main[12], h2_commit_qc(11, main[11]));
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 11));
        assert_eq!(got.source, Some(SeedSource::EmbeddedHeaderQc));

        let commit_lock = SeedInputs {
            lock: Some(commit_qc(18, main[18])),
            ..inputs
        };
        assert_eq!(
            seed(&commit_lock, &chain).source,
            Some(SeedSource::CommitDomainLock)
        );
    }

    /// The highest candidate that verifies wins; an unverifiable or
    /// unreadable one is skipped, never taken.
    #[test]
    fn the_highest_verified_candidate_wins() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let chain = seed_chain(store);
        let mut forged = commit_qc(29, main[29]);
        forged.block_hash = main[28];
        let inputs = SeedInputs {
            marker: Some(Ok(forged)),
            snapshot_commit: Some(commit_qc(20, main[20])),
            lock: Some(commit_qc(24, main[24])),
            head: Some(main[30]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 24));
        assert_eq!(got.source, Some(SeedSource::CommitDomainLock));
        assert_eq!(got.skipped.len(), 1);

        let unreadable = SeedInputs {
            marker: Some(Err("checksum mismatch".into())),
            ..inputs
        };
        assert_eq!(seed(&unreadable, &chain).marker, at(&main, 24));
    }

    /// Coordinator condition (2): an embedded QC counts only when the block
    /// it certifies is on the hash-linked walk from the head, and C is that
    /// certified block, not the header carrying it.
    #[test]
    fn an_embedded_qc_seeds_the_block_it_certifies_on_the_walk() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let fork = build(&store, 20, 2);
        let mut chain = seed_chain(store);
        // A valid QC for a fork block carried by a main header: not on the
        // walk, ignored.
        chain.embedded.insert(main[19], h2_commit_qc(18, fork[18]));
        chain.embedded.insert(main[16], h2_commit_qc(15, main[15]));
        // A fork header's QC is not on the walk from the main head.
        chain.embedded.insert(fork[20], h2_commit_qc(19, fork[19]));
        let inputs = SeedInputs {
            head: Some(main[20]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &chain);
        assert_eq!(
            got.marker,
            at(&main, 15),
            "the certified block, not its carrier main[16]"
        );
        // A QC whose signature fails is skipped and the next one is used.
        let mut bad = h2_commit_qc(17, main[17]);
        bad.aggregate_signature = h2_commit_qc(17, main[16]).aggregate_signature;
        chain.embedded.insert(main[18], bad);
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 15));
        assert_eq!(got.skipped[0].0, SeedSource::EmbeddedHeaderQc);
    }

    /// Second review, findings 1 and 5: after start, a newly known block
    /// re-seeds a Genesis or Unavailable resolver from the verified CommitQCs
    /// on the walk down from it; without one, Genesis closes to Unavailable.
    #[test]
    fn a_new_block_reseeds_or_closes_genesis() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let mut chain = seed_chain(Arc::clone(&store));
        let resolver = MarkerResolver::new(Marker::Genesis, seed_chain(Arc::clone(&store)))
            .with_reseed(identity(), set());
        resolver.note_block(main[1]);
        assert_eq!(resolver.marker(), Marker::Genesis, "height 1 keeps genesis");
        resolver.note_block(main[20]);
        assert_eq!(
            resolver.marker(),
            Marker::Unavailable,
            "a block above height 1 with nothing verified on its walk"
        );
        // A header carrying a verified CommitQC for main[15] arrives.
        chain.embedded.insert(main[16], h2_commit_qc(15, main[15]));
        let resolver =
            MarkerResolver::new(Marker::Unavailable, chain).with_reseed(identity(), set());
        resolver.note_block(main[20]);
        assert_eq!(resolver.marker(), at(&main, 15));
        // Committed: a note changes nothing.
        resolver.note_block(main[3]);
        assert_eq!(resolver.marker(), at(&main, 15));
    }

    /// Coordinator condition (4) and genesis: nothing verified on a chain
    /// with blocks waits (never genesis); an empty chain is genesis.
    #[test]
    fn no_verified_source_on_a_chain_with_blocks_waits() {
        let store = Arc::new(Store::default());
        let main = build(&store, 5, 1);
        let chain = seed_chain(store);
        let with_blocks = SeedInputs {
            head: Some(main[5]),
            chain_has_blocks: true,
            ..Default::default()
        };
        assert_eq!(seed(&with_blocks, &chain).marker, Marker::Unavailable);
        assert_eq!(seed(&SeedInputs::default(), &chain).marker, Marker::Genesis);
    }

    /// CP1 start with the anchor QC on Q = P+1 and on Q = P+k: C is Q. With
    /// the verified headers P+1..Q stored (the init appends them), a child
    /// of Q is allowed; without them votes wait, never allow.
    #[test]
    fn a_cp1_anchor_seeds_q_at_p_plus_one_and_at_p_plus_k() {
        for k in [1u64, 7] {
            let store = Arc::new(Store::default());
            let p = 40u64;
            let main = build(&store, p + k + 1, 1);
            let q = main[(p + k) as usize];
            let above: Vec<_> = ((p + 1)..=(p + k + 1))
                .map(|n| (main[n as usize], store.remove(&main[n as usize]).unwrap()))
                .collect();
            let chain = seed_chain(store.clone());
            let inputs = SeedInputs {
                cp1_anchor: Some(commit_qc(1000 + k, q)),
                head: Some(main[p as usize]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(
                got.marker,
                Marker::Committed {
                    hash: q,
                    view: 1000 + k
                }
            );
            assert_eq!(got.source, Some(SeedSource::Cp1Anchor));
            let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()).links);
            let child = main[(p + k + 1) as usize];
            assert_eq!(
                resolver.verdict(child, Some(q)),
                Verdict::Wait(Wait::HeadUnknown),
                "k = {k}: Q's header not stored yet"
            );
            for (hash, raw) in above {
                store.put(hash, raw.to_vec());
            }
            assert_eq!(resolver.verdict(child, None), Verdict::Allow, "k = {k}");
            assert_eq!(
                resolver.verdict(main[(p + 1) as usize], None),
                Verdict::Allow
            );
        }
    }

    /// Real Profile-1 headers (the V1 vector) are links, and an embedded QC
    /// is read from them.
    #[test]
    fn profile1_headers_are_links() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json");
        let vector: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let store = Arc::new(Store::default());
        let mut hashes = Vec::new();
        for entry in vector["headers"].as_array().unwrap() {
            let raw = alloy_primitives::hex::decode(entry["rlp"].as_str().unwrap()).unwrap();
            let hash = keccak256(&raw);
            store.put(hash, raw);
            hashes.push(hash);
        }
        assert!(hashes.len() >= 2);
        let links =
            HashBoundLinks::new(move |hash: &B256| store.0.lock().unwrap().get(hash).cloned());
        let first = links.link(hashes[0]).expect("a Profile-1 header is a link");
        let second = links.link(hashes[1]).expect("a Profile-1 header is a link");
        assert_eq!(second.parent, hashes[0]);
        assert_eq!(second.height, first.height + 1);
    }
}
