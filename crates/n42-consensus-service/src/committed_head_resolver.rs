//! devlog-283 step 2b: the orchestrator's committed-head resolver.
//!
//! - C is the highest commit that verifies: the marker `committed_head.bin`,
//!   other stored CommitQCs, those in stored headers, or one a peer sends. A
//!   source that cannot be read or verified is an ERROR line beside a verified
//!   one; with none, every gated vote waits and the peers are asked (ruling 60,
//!   amendment 1).
//! - Links come from headers looked up BY HASH, and a header counts only
//!   when its encoding hashes to the hash asked for. So every link on a walk
//!   is hash-bound to its child, and the walk from a block (or from C) is
//!   hash-linked to C's block hash; nothing is looked up by height.
//! - A missing header is a wait, never an allow and never a refuse, and is
//!   asked for. A long walk takes [`WALK_BUDGET`] headers a call and goes on
//!   with the next one; no length leaves a node waiting.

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

/// The headers a verdict walks in one call, and the start looks through at once.
/// Longer ways go on with the next call.
pub const MAX_WALK: u64 = 1024;

/// Deciding a pending or start-source commit against C walks parent links
/// with no total bound (second review 12-17, finding 1). Each call
/// walks at most this many headers in total and keeps a cursor per pending
/// commit, so a long gap is decided over several re-decides and the
/// consensus loop is never held by a long walk.
pub const WALK_BUDGET: u64 = 1024;

/// The least interval between two re-decides (each walks at most
/// [`WALK_BUDGET`] headers for the pending commits and as many for the start's
/// lower sources); a newly held commit is decided at once.
const REDECIDE_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// The least interval between two looks for CommitQCs in the headers of the
/// newest block and of the lock's block, while a commit is known.
const HEADER_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Placed commits remembered, so that a late copy costs no walk.
const SETTLED_KEPT: usize = 64;

/// Walks kept: a vote asks for four at most, a new block adds its own.
const WALKS_KEPT: usize = 16;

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
/// chain holds any block above the genesis block `genesis_hash`.
pub fn load_marker(
    vote_log_path: &Path,
    validator_set: &ValidatorSet,
    profile: ConsensusSigningProfile,
    chain_has_blocks: bool,
    genesis_hash: B256,
) -> Marker {
    match crate::persistence::load_committed_head(vote_log_path) {
        Ok(Some(qc)) => verified_marker(&qc, validator_set, profile),
        Ok(None) if !chain_has_blocks => Marker::Genesis { hash: genesis_hash },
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
                "committed-head marker does not verify (devlog-283)"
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
    /// The execution store's head (height, hash). Under [`Marker::Genesis`] it
    /// must lead down to genesis over headers that carry no CommitQC, whatever
    /// path filled the store (delta review A: the rule does not depend on
    /// import events reaching the engine).
    store_head: Option<StoreHead>,
    /// The last walks down parent links, newest first: where each got.
    walks: std::sync::Mutex<Vec<Walk>>,
    /// The engine's lock: a verified certificate, `None` for the genesis one.
    lock: std::sync::Mutex<Option<QuorumCertificate>>,
    /// The highest verified commit seen, placed or not.
    known: std::sync::Mutex<Option<QuorumCertificate>>,
    /// C and the lock last seen on one chain.
    lock_placed: std::sync::Mutex<Option<(B256, u64, B256)>>,
    /// Looks for CommitQCs in headers: how far each got.
    scans: std::sync::Mutex<Vec<HeaderScan>>,
    /// The newest block told by [`CommittedHeadResolver::note_block`], and the
    /// stored head at the start.
    newest: std::sync::Mutex<Option<B256>>,
    looked_at: std::sync::Mutex<Option<std::time::Instant>>,
    look_every: std::time::Duration,
    /// Under Genesis: the last look at the store's chain ended in a wait.
    genesis_waits: std::sync::atomic::AtomicBool,
    /// The height in the CP1 anchor record: places the anchor while its own
    /// header is missing.
    anchor_height: Option<u64>,
    /// The last walk to genesis from the store head.
    store_walk: std::sync::Mutex<Option<GenesisWalk>>,
    /// Verified start sources not placed against C yet. They never hold a
    /// vote; one seen on another chain records the divergence.
    below: std::sync::Mutex<Vec<BelowCheck>>,
    /// Where a divergence is recorded so that it survives a restart.
    divergence_flag: Option<std::path::PathBuf>,
    /// The divergence flag is on disk, synced (written here or found at
    /// start).
    divergence_on_disk: std::sync::atomic::AtomicBool,
    /// A flag whose write failed: tried again at the next commit and once a
    /// minute.
    unwritten_flag: std::sync::Mutex<Option<DivergenceFlag>>,
    /// Unix seconds of the last per-minute divergence ERROR.
    diverged_logged_at: std::sync::atomic::AtomicU64,
    /// 12-17 ruling: verified commits whose relation to C is not decided
    /// yet, by view: the engine's own, those in headers here and those that
    /// peers sent. At most [`PENDING_COMMITS_MAX`].
    pending: std::sync::Mutex<std::collections::BTreeMap<u64, PendingCommit>>,
    /// Unix seconds of the last per-minute "pending too long" ERROR.
    pending_logged_at: std::sync::atomic::AtomicU64,
    /// The same for a waiting commit that the voted chain passes by.
    passed_by_logged_at: std::sync::atomic::AtomicU64,
    /// [`REDECIDE_EVERY`]; zero in most tests.
    redecide_every: std::time::Duration,
    /// When the last re-decide ran.
    redecided_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// The last commits shown to be C or its ancestors, as `(view, block)`: a
    /// late copy of one costs no walk.
    settled: std::sync::Mutex<std::collections::VecDeque<(u64, B256)>>,
    /// Whose turn it is among the lower commits without a header.
    asked: std::sync::atomic::AtomicUsize,
}

/// A verified commit held until its relation to C is decided.
#[derive(Debug, Clone)]
struct PendingCommit {
    qc: QuorumCertificate,
    since: std::time::Instant,
    /// Where the walk deciding it stopped.
    cursor: Option<WalkCursor>,
    /// Why it has no place yet.
    reason: &'static str,
    /// The operator was told that it waits.
    told: bool,
    /// Decided: it extends C (handed back for the marker write; admitted
    /// without a new walk while C is still `extends`). [`B256::ZERO`]: placed
    /// against the lock while no commit was known.
    extends: Option<B256>,
    /// C when it was first held, for a commit above it.
    base: Option<B256>,
    /// The higher commit whose chain was seen to lead through this one: headers
    /// do not change, so the way is not walked again.
    under: Option<B256>,
    /// C's chain does not lead through it: votes wait until it is decided.
    suspect: bool,
}

impl PendingCommit {
    /// Tells the operator once that this commit waits.
    fn tell(&mut self) {
        if std::mem::replace(&mut self.told, true) {
            return;
        }
        metrics::counter!("n42_committed_head_waiting_commits_total").increment(1);
        tracing::info!(
            target: "n42::cl::committed_head",
            view = self.qc.view,
            block_hash = %self.qc.block_hash,
            reason = self.reason,
            "verified commit kept until headers place it; votes are held against the highest \
             one only (ruling 60)"
        );
    }
}

/// A walk resumed from `block` at `height`. C moves only to its own descendants,
/// so a block on the way down from C is on the way down from every later C.
#[derive(Debug, Clone, Copy)]
struct WalkCursor {
    block: B256,
    height: u64,
}

/// How far a walk from `start` down to height `target` got: `block`, the
/// ancestor at `height`.
#[derive(Debug, Clone, Copy)]
struct Walk {
    start: B256,
    target: u64,
    stop: Option<B256>,
    block: B256,
    height: u64,
}

/// A look for CommitQCs in the headers from `start` down to C: the next header
/// is `at`.
#[derive(Debug, Clone, Copy)]
struct HeaderScan {
    start: B256,
    at: B256,
    done: bool,
}

/// How far the walk from `start` down to genesis got. At height 0 it is done:
/// `start` stands on `block`.
#[derive(Debug, Clone, Copy)]
struct GenesisWalk {
    start: B256,
    block: B256,
    height: u64,
}

/// Where a walk to genesis ended this time.
enum WalkEnd {
    /// The hash at height 0.
    Zero(B256),
    /// This header carries a CommitQC.
    Carrier(B256),
    Wait(n42_consensus::committed_head::Wait),
}

/// A start source below C (see [`MarkerResolver::with_seed_sources`]), placed
/// against `head`: the C of the start, or the first one after it.
#[derive(Debug, Clone)]
struct BelowCheck {
    source: SeedSource,
    qc: QuorumCertificate,
    head: Option<B256>,
    cursor: Option<WalkCursor>,
    /// Headers walked so far.
    headers: u64,
    /// It had no turn yet, or the last one stopped at a missing header.
    waiting: bool,
    /// When its last "stopped at a missing header" line was written.
    stopped_at: Option<std::time::Instant>,
    /// Another block is at the height the anchor's record names: votes wait until
    /// the anchor's header and the walk decide.
    suspect: bool,
}

fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The bound on waiting commits; see [`MarkerResolver::hold_pending`] for a full
/// list.
pub const PENDING_COMMITS_MAX: usize = 1024;

/// A pending commit older than this is reported at ERROR once a minute.
pub const PENDING_ALERT_SECS: u64 = 60;

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True at most once per minute per `slot` (a compare-and-swap on the last
/// unix second it returned true).
fn once_a_minute(slot: &std::sync::atomic::AtomicU64) -> bool {
    let now = unix_secs();
    let last = slot.load(std::sync::atomic::Ordering::Relaxed);
    now >= last.saturating_add(60)
        && slot
            .compare_exchange(
                last,
                now,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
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
            walks: Default::default(),
            lock: Default::default(),
            known: Default::default(),
            lock_placed: Default::default(),
            scans: Default::default(),
            newest: Default::default(),
            looked_at: Default::default(),
            look_every: if cfg!(test) {
                std::time::Duration::ZERO
            } else {
                HEADER_LOOK_EVERY
            },
            genesis_waits: Default::default(),
            anchor_height: None,
            store_walk: Default::default(),
            below: Default::default(),
            redecide_every: if cfg!(test) {
                std::time::Duration::ZERO
            } else {
                REDECIDE_EVERY
            },
            divergence_flag: None,
            divergence_on_disk: std::sync::atomic::AtomicBool::new(false),
            unwritten_flag: std::sync::Mutex::new(None),
            diverged_logged_at: std::sync::atomic::AtomicU64::new(0),
            pending: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            pending_logged_at: std::sync::atomic::AtomicU64::new(0),
            passed_by_logged_at: std::sync::atomic::AtomicU64::new(0),
            redecided_at: std::sync::Mutex::new(None),
            settled: Default::default(),
            asked: Default::default(),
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
        self.divergence_on_disk
            .store(path.exists(), std::sync::atomic::Ordering::SeqCst);
        self.divergence_flag = Some(path);
        self
    }

    fn set(&self, marker: Marker) {
        // Writers run on the orchestrator task that owns the engine: advance
        // after the marker write, admit_commit, note_block on import/check
        // events, and the checks of the store and of the start's sources.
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

    /// The pending commits as `(view, block)`, lowest view first.
    pub fn pending(&self) -> Vec<(u64, B256)> {
        self.pending_map()
            .values()
            .map(|p| (p.qc.view, p.qc.block_hash))
            .collect()
    }

    fn pending_map(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<u64, PendingCommit>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The gauge of the commits that wait: held, and looked at in vain.
    fn set_pending_gauge(&self, pending: &std::collections::BTreeMap<u64, PendingCommit>) {
        let waiting = pending.values().filter(|entry| entry.told).count();
        metrics::gauge!("n42_committed_head_pending_commits").set(waiting as f64);
    }

    /// Keeps a verified commit until headers show it to be C or C's ancestor, or
    /// it becomes C: no view and no height drops it. Votes are held against the
    /// highest one only ([`Self::settle`]). Over the bound the one below the
    /// highest is lost, with an ERROR line: that costs an alarm, not a vote. A
    /// suspect one holds every vote, so another is lost before it. Another block
    /// at a held commit's view is the fork alarm. `waits_for` is why it has no
    /// place; `None` for one that the next re-decide looks at first.
    fn hold_pending(
        &self,
        qc: &QuorumCertificate,
        waits_for: Option<&'static str>,
        cursor: Option<WalkCursor>,
    ) {
        let (c, c_view) = match self.marker() {
            Marker::Committed { hash, view } => (Some(hash), view),
            _ => (None, 0),
        };
        let mut pending = self.pending_map();
        if let Some(held) = pending.get(&qc.view).map(|entry| entry.qc.clone()) {
            drop(pending);
            if held.block_hash != qc.block_hash {
                self.record_conflict(held.block_hash, held.view, qc, "two_blocks_in_one_view");
            }
            return;
        }
        let mut entry = PendingCommit {
            qc: qc.clone(),
            since: std::time::Instant::now(),
            cursor,
            reason: waits_for.unwrap_or("found"),
            told: false,
            extends: None,
            base: c.filter(|_| qc.view > c_view),
            under: None,
            suspect: false,
        };
        if waits_for.is_some() {
            entry.tell();
        }
        pending.insert(qc.view, entry);
        let between = || pending.values().rev().skip(1).take(PENDING_COMMITS_MAX - 1);
        let lost = between()
            .find(|entry| !entry.suspect)
            .or_else(|| between().next())
            .map(|entry| entry.qc.view)
            .filter(|_| pending.len() > PENDING_COMMITS_MAX);
        if let Some(lost) = lost.and_then(|view| pending.remove(&view)) {
            tracing::error!(
                target: "n42::cl::committed_head",
                view = lost.qc.view,
                block_hash = %lost.qc.block_hash,
                max = PENDING_COMMITS_MAX,
                "waiting commits at their bound: this verified commit is no longer looked for; \
                 the lowest and the highest are kept (ruling 60)"
            );
        }
        self.set_pending_gauge(&pending);
    }

    /// Tells the operator once about each commit that a re-decide left without a
    /// place. The `ready` ones become C now.
    fn tell_waiting(&self, ready: &[QuorumCertificate]) {
        let mut pending = self.pending_map();
        for entry in pending.values_mut() {
            if !ready.iter().any(|qc| qc.view == entry.qc.view) {
                entry.tell();
            }
        }
        self.set_pending_gauge(&pending);
    }

    /// Forgets a waiting commit that headers show to be C or its ancestor.
    fn settle_pending(&self, qc: &QuorumCertificate) {
        self.note_settled(qc.view, qc.block_hash);
        let mut pending = self.pending_map();
        if pending
            .get(&qc.view)
            .is_some_and(|entry| entry.qc.block_hash == qc.block_hash)
        {
            pending.remove(&qc.view);
            self.set_pending_gauge(&pending);
        }
    }

    fn note_settled(&self, view: u64, block: B256) {
        let mut settled = locked(&self.settled);
        if !settled.contains(&(view, block)) {
            settled.push_front((view, block));
            settled.truncate(SETTLED_KEPT);
        }
    }

    /// What [`Self::hold_pending`] came to: a second block in one view is a
    /// conflict.
    fn after_hold(&self) -> CommitAdmission {
        if matches!(self.marker(), Marker::Diverged { .. }) {
            CommitAdmission::Conflict
        } else {
            CommitAdmission::Pending
        }
    }

    /// The highest verified commit without a place, `(view, block)`: a waiting
    /// one above C, or C itself while its header is missing.
    fn unplaced(&self) -> Option<(u64, B256)> {
        let highest = self
            .pending_map()
            .last_key_value()
            .map(|(view, entry)| (*view, entry.qc.block_hash));
        match self.marker() {
            Marker::Committed { hash, view } => highest
                .filter(|(at, _)| *at > view)
                .or_else(|| self.links.link(hash).is_none().then_some((view, hash))),
            Marker::Diverged { .. } => None,
            _ => highest,
        }
    }

    /// Records a divergence: writes the flag (both sides and the CommitQC),
    /// turns [`Marker::Diverged`] and logs an ERROR. The marker file is not
    /// touched (C stays).
    fn record_divergence(&self, qc: &QuorumCertificate, reason: &'static str) {
        if let Marker::Committed { hash, view } = self.marker() {
            self.record_conflict(hash, view, qc, reason);
        }
    }

    /// [`Self::record_divergence`] of `qc` from the committed block `head`, or
    /// from another certificate's.
    fn record_conflict(
        &self,
        head: B256,
        head_view: u64,
        qc: &QuorumCertificate,
        reason: &'static str,
    ) {
        if matches!(self.marker(), Marker::Diverged { .. }) {
            return;
        }
        let height = |hash| self.links.link(hash).map(|link| link.height);
        let flag = DivergenceFlag {
            head,
            head_height: height(head),
            head_view,
            commit: qc.block_hash,
            commit_height: height(qc.block_hash),
            commit_view: qc.view,
            reason: reason.to_string(),
            commit_qc_bincode_hex: bincode::serialize(qc).map(hex::encode).unwrap_or_default(),
        };
        *self.unwritten() = Some(flag.clone());
        let written = self.write_flag_if_unwritten();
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
            flag_written = written,
            "a verified commit does not extend the committed head: divergence \
             evidence; the marker is kept and this node refuses every vote and \
             proposal until an operator removes the divergence flag (devlog-283 \
             point 3)"
        );
    }

    fn unwritten(&self) -> std::sync::MutexGuard<'_, Option<DivergenceFlag>> {
        self.unwritten_flag
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes a flag that is not on disk yet; returns whether one is. A
    /// resolver without a flag path records nothing durable.
    fn write_flag_if_unwritten(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let mut unwritten = self.unwritten();
        if let (Some(path), Some(flag)) = (self.divergence_flag.as_deref(), unwritten.as_ref()) {
            match write_divergence_flag(path, flag) {
                Ok(()) => {
                    *unwritten = None;
                    self.divergence_on_disk.store(true, SeqCst);
                    crate::qualification_abort_at("divergence_flag_persisted");
                }
                Err(error) => tracing::error!(
                    target: "n42::cl::committed_head",
                    %error,
                    flag = %path.display(),
                    "could not write the divergence flag: do not restart this node; the \
                     conflicting commit is kept out of the durable lock"
                ),
            }
        }
        self.divergence_on_disk.load(SeqCst)
    }

    /// ERROR once a minute while a pending commit is older than
    /// [`PENDING_ALERT_SECS`], naming the oldest one.
    fn log_long_pending_each_minute(&self) -> bool {
        let oldest = {
            let pending = self.pending_map();
            pending
                .values()
                .min_by_key(|p| p.since)
                .map(|p| (p.qc.view, p.qc.block_hash, p.since.elapsed(), pending.len()))
        };
        let Some((view, block, waited, len)) = oldest else {
            return false;
        };
        if waited.as_secs() < PENDING_ALERT_SECS || !once_a_minute(&self.pending_logged_at) {
            return false;
        }
        tracing::error!(
            target: "n42::cl::committed_head",
            view,
            block_hash = %block,
            waited_s = waited.as_secs(),
            pending = len,
            "a verified commit is pending for over a minute: its block's links have not \
             reached this node; a vote on another block waits (ruling 60)"
        );
        true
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
        self.write_flag_if_unwritten();
        tracing::error!(
            target: "n42::cl::committed_head",
            %head,
            %commit,
            flag = ?self.divergence_flag,
            "voting halted: a verified commit conflicted with the committed head; an operator \
             must investigate and remove the divergence flag (devlog-283)"
        );
    }

    /// Under [`Marker::Genesis`]: a store head above 0 must stand on genesis
    /// with no CommitQC in any of its headers (forkchoice also moves to
    /// uncommitted blocks). A CommitQC re-seeds, or closes Genesis to
    /// Unavailable when it does not verify here; so does another genesis. The
    /// wait of a walk that is not through is returned.
    fn check_genesis_against_store(&self) -> Option<Verdict> {
        let wait = self.look_at_the_store_head();
        self.genesis_waits
            .store(wait.is_some(), std::sync::atomic::Ordering::Relaxed);
        wait
    }

    fn look_at_the_store_head(&self) -> Option<Verdict> {
        let Marker::Genesis { hash: genesis } = self.marker() else {
            return None;
        };
        // A failed read says nothing about the chain (an empty store reads
        // Some((0, hash))): wait and read again.
        let Some((height, head)) = self.store_head.as_ref()?() else {
            static LOGGED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if once_a_minute(&LOGGED_AT) {
                tracing::warn!(
                    target: "n42::cl::committed_head",
                    "the execution store head could not be read: votes wait until it can \
                     (ruling 60)"
                );
            }
            return Some(Verdict::Wait(
                n42_consensus::committed_head::Wait::HeadUnknown,
            ));
        };
        if height == 0 {
            return None;
        }
        let from = match self.walk_to_genesis(head) {
            WalkEnd::Zero(hash) if hash == genesis => return None,
            WalkEnd::Zero(_) => head,
            WalkEnd::Wait(wait) => return Some(Verdict::Wait(wait)),
            WalkEnd::Carrier(carrier) => carrier,
        };
        if let Some((identity, set)) = &self.reseed
            && let Some(qc) = embedded_commits(&self.links, from, *identity, set, &mut Vec::new())
                .into_iter()
                .next()
        {
            tracing::info!(
                target: "n42::cl::committed_head",
                block = %qc.block_hash,
                view = qc.view,
                from = %head,
                "commit found on the walk from the store head (devlog-283)"
            );
            self.note_known(&qc);
            // Below the lock its place is not shown yet: strict wait.
            if self.against_lock(qc.view, qc.block_hash) == Verdict::Allow {
                self.set(Marker::Committed {
                    hash: qc.block_hash,
                    view: qc.view,
                });
            } else {
                self.set(Marker::Unavailable);
                self.offer_commit(&qc);
            }
            return None;
        }
        self.set(Marker::Unavailable);
        tracing::warn!(
            target: "n42::cl::committed_head",
            store_head = %head,
            height,
            "the store's chain names a commit that does not verify here, or another genesis: \
             votes wait for a verified commit (devlog-283)"
        );
        None
    }

    /// Re-seeds from the CommitQCs embedded in headers when a block becomes
    /// known, and from the lock's block and the stored head.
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

impl<L: ChainView + EmbeddedQcs + Send + Sync> MarkerResolver<L> {
    /// `verdict` for `block`, as the commits not placed yet change it (ruling 60,
    /// amendment 1, point 2). A refusal stays a refusal. While C's own header or
    /// a pending commit's links are missing, a block shown to extend that commit
    /// goes. One shown to extend the lock's block goes only while a link between it
    /// and C is missing (correction 3): with every link here, the commit is on that
    /// way or the block waits. Any other waits.
    fn settle(&self, verdict: Verdict, block: B256, parent: Option<B256>) -> Verdict {
        use n42_consensus::committed_head::Wait as W;
        let marker = self.marker();
        if matches!(verdict, Verdict::Refuse(_)) || marker == Marker::Unavailable {
            return verdict;
        }
        if locked(&self.below).iter().any(|check| check.suspect)
            || self.pending_map().values().any(|entry| entry.suspect)
        {
            return Verdict::Wait(W::MissingLink);
        }
        let Some((view, commit)) = self.unplaced() else {
            return verdict;
        };
        match self.met_on_the_way(block, parent, commit) {
            Ok(true) => return self.settle_lower(view, commit),
            Ok(false) => {
                self.log_long_pending_each_minute();
                if verdict == Verdict::Allow && once_a_minute(&self.passed_by_logged_at) {
                    tracing::error!(
                        target: "n42::cl::committed_head",
                        view,
                        block_hash = %commit,
                        on = %block,
                        head = ?marker,
                        "a verified commit is not on the chain from this block down to the \
                         committed head: no vote and no proposal until its headers decide \
                         (ruling 60)"
                    );
                }
                return match verdict {
                    Verdict::Allow => Verdict::Wait(W::PendingCommit),
                    other => other,
                };
            }
            Err(W::WalkTooLong) => return Verdict::Wait(W::WalkTooLong),
            Err(_) => {}
        }
        // A link down to the head is missing. Every certificate after a commit
        // extends it, so a lock above the commit's view stands on it. In its own
        // view only its own block does.
        let lock = locked(&self.lock)
            .as_ref()
            .filter(|lock| lock.view > view)
            .map(|lock| lock.block_hash);
        if lock
            .into_iter()
            .chain([commit])
            .any(|target| self.shown_to_extend(block, parent, target))
        {
            return Verdict::Allow;
        }
        self.log_long_pending_each_minute();
        match verdict {
            Verdict::Allow => Verdict::Wait(W::PendingCommit),
            other => other,
        }
    }

    /// The block stands on the highest waiting commit (`view`, `commit`): the lower
    /// ones above C have to be on the way from there down to C, each below the
    /// one before it. One that is passed by is on another chain: held until it is
    /// decided. A missing link ends the look.
    fn settle_lower(&self, view: u64, commit: B256) -> Verdict {
        use n42_consensus::committed_head::Wait as W;
        let c_view = self.committed_view().unwrap_or(0);
        if view <= c_view {
            return Verdict::Allow;
        }
        let lower: Vec<_> = self
            .pending_map()
            .range(c_view + 1..view)
            .rev()
            .map(|(view, entry)| (*view, entry.qc.block_hash, entry.under))
            .collect();
        let mut from = commit;
        for (view, block, under) in lower {
            if under == Some(from) {
                from = block;
                continue;
            }
            match self.met_on_the_way(from, None, block) {
                Ok(true) => {
                    if let Some(entry) = self.pending_map().get_mut(&view) {
                        entry.under = Some(from);
                    }
                    from = block;
                }
                Ok(false) => {
                    if let Some(entry) = self.pending_map().get_mut(&view)
                        && !std::mem::replace(&mut entry.suspect, true)
                    {
                        tracing::error!(
                            target: "n42::cl::committed_head",
                            view,
                            block_hash = %block,
                            above = %commit,
                            "a verified commit is not on the chain from a higher one down to \
                             the committed head: votes wait until its headers decide (ruling 60)"
                        );
                    }
                    return Verdict::Wait(W::MissingLink);
                }
                Err(W::WalkTooLong) => return Verdict::Wait(W::WalkTooLong),
                Err(_) => break,
            }
        }
        Verdict::Allow
    }

    /// Whether the way from `block` (its `parent` while the block is not stored)
    /// down to the committed head meets `commit`, whose header need not be here.
    /// An error while the way is not through.
    fn met_on_the_way(
        &self,
        block: B256,
        parent: Option<B256>,
        commit: B256,
    ) -> Result<bool, n42_consensus::committed_head::Wait> {
        use n42_consensus::committed_head::Wait as W;
        if block == commit || parent == Some(commit) {
            return Ok(true);
        }
        let head = match self.marker() {
            Marker::Genesis { hash } | Marker::Committed { hash, .. } => self.height_of(hash),
            _ => None,
        };
        let from = self.stored_from(block, parent);
        let (Some(head), Some((from, height))) = (head, from) else {
            return Err(W::MissingLink);
        };
        if height < head {
            return Ok(false);
        }
        self.descend(from, height, head, Some(commit))
            .map(|reached| reached == commit)
            .map_err(|(wait, _)| wait)
    }

    /// `block`, or its `parent` while the block is not stored, with its height.
    fn stored_from(&self, block: B256, parent: Option<B256>) -> Option<(B256, u64)> {
        match self.links.link(block) {
            Some(link) => Some((block, link.height)),
            None => parent.and_then(|parent| Some((parent, self.height_of(parent)?))),
        }
    }

    /// Whether the links here show that `block` (its `parent` while the block is
    /// not stored) is `target` or a descendant. `target`'s own header need not
    /// be here.
    fn shown_to_extend(&self, block: B256, parent: Option<B256>, target: B256) -> bool {
        if block == target || parent == Some(target) {
            return true;
        }
        let Some((from, height)) = self.stored_from(block, parent) else {
            return false;
        };
        match self.height_of(target) {
            Some(at) if at > height => false,
            Some(at) => self.descend(from, height, at, None) == Ok(target),
            None => self.descend(from, height, 0, Some(target)) == Ok(target),
        }
    }

    /// The height of a block whose header is here, or of genesis.
    fn height_of(&self, block: B256) -> Option<u64> {
        let genesis = self
            .reseed
            .as_ref()
            .is_some_and(|(identity, _)| identity.genesis_hash == block)
            || matches!(self.marker(), Marker::Genesis { hash } if hash == block);
        if genesis {
            return Some(0);
        }
        self.links.link(block).map(|link| link.height)
    }

    /// The ancestor at height `target` of `start` (at `height`): at most
    /// [`WALK_BUDGET`] links a call, and the next call goes on where this one
    /// stopped, also one that starts higher on the same chain. `stop` ends it at
    /// that block, whose height is not known. An error names the block the walk
    /// is at: with a missing link, the one to fetch.
    fn descend(
        &self,
        start: B256,
        height: u64,
        target: u64,
        stop: Option<B256>,
    ) -> Result<B256, (n42_consensus::committed_head::Wait, B256)> {
        use n42_consensus::committed_head::Wait as W;
        let mut walks = locked(&self.walks);
        let (mut block, mut at) = (start, height);
        let mut budget = WALK_BUDGET;
        let end = loop {
            // A search by hash takes only kept walks of the same search: another
            // one may have gone past the block. One may end where another starts.
            while let Some(walk) = walks
                .iter()
                .filter(|walk| walk.start == block && walk.stop == stop)
                .filter(|walk| walk.height >= target && walk.height < at)
                .min_by_key(|walk| walk.height)
            {
                (block, at) = (walk.block, walk.height);
            }
            if at == target || stop == Some(block) {
                break Ok(block);
            }
            if budget == 0 {
                break Err((W::WalkTooLong, block));
            }
            match self.links.link(block) {
                Some(link) if link.height == at => block = link.parent,
                // A header whose height disagrees with its child's is not a link
                // the walk can trust.
                _ => break Err((W::MissingLink, block)),
            }
            at -= 1;
            budget -= 1;
        };
        walks.retain(|walk| (walk.start, walk.target, walk.stop) != (start, target, stop));
        walks.insert(
            0,
            Walk {
                start,
                target,
                stop,
                block,
                height: at,
            },
        );
        walks.truncate(WALKS_KEPT);
        end
    }

    /// The first missing header on the way from `start` down to `target`, or
    /// down to `stop`.
    fn gap(&self, start: B256, target: u64, stop: Option<B256>) -> Option<B256> {
        use n42_consensus::committed_head::Wait as W;
        let Some(height) = self.height_of(start) else {
            return Some(start);
        };
        if height <= target {
            return None;
        }
        match self.descend(start, height, target, stop) {
            Err((W::MissingLink, at)) => Some(at),
            _ => None,
        }
    }

    /// The first missing header between `block`, whose own is here, and C, from
    /// the higher one down.
    fn gap_to_c(&self, block: B256) -> Option<B256> {
        let Marker::Committed { hash, .. } = self.marker() else {
            return None;
        };
        let (at, top) = (self.height_of(block)?, self.height_of(hash)?);
        if at > top {
            self.gap(block, top, None)
        } else {
            self.gap(hash, at, None)
        }
    }

    /// Whether the verified commit (`view`, `block`) and the lock are on one
    /// chain (ruling 60, amendment 1, point 2). (a) A commit above the lock's
    /// view, or the lock's own block: the lock follows it. (b) Below the lock's
    /// view: by headers. Two blocks in one view, or two chains: refused.
    fn against_lock(&self, view: u64, block: B256) -> Verdict {
        use n42_consensus::committed_head::{Refuse as R, Wait as W};
        let Some((lock_view, lock)) = locked(&self.lock)
            .as_ref()
            .map(|lock| (lock.view, lock.block_hash))
        else {
            return Verdict::Allow;
        };
        if view > lock_view || block == lock {
            return Verdict::Allow;
        }
        let other = Verdict::Refuse(R::ConflictsWithHead);
        if view == lock_view {
            return other;
        }
        let walked = match (self.height_of(block), self.height_of(lock)) {
            (_, None) => return Verdict::Wait(W::MissingLink),
            (Some(at), Some(top)) if at <= top => self.descend(lock, top, at, None),
            // An older block certified again: the commit stands on it.
            (Some(top), Some(at)) => self
                .descend(block, top, at, None)
                .map(|reached| if reached == lock { block } else { reached }),
            (None, Some(top)) => match self.descend(lock, top, 0, Some(block)) {
                Ok(reached) if reached == block => Ok(block),
                Ok(_) => return Verdict::Wait(W::HeadUnknown),
                Err((wait, _)) => return Verdict::Wait(wait),
            },
        };
        match walked {
            Ok(reached) if reached == block => Verdict::Allow,
            Ok(_) => other,
            Err((wait, _)) => Verdict::Wait(wait),
        }
    }

    /// The lock is not placed yet: only what stands on its block goes.
    fn hold_for_lock(
        &self,
        verdict: Verdict,
        block: B256,
        parent: Option<B256>,
        waiting: Option<(B256, n42_consensus::committed_head::Wait)>,
    ) -> Verdict {
        match waiting {
            Some((lock, wait))
                if verdict == Verdict::Allow && !self.shown_to_extend(block, parent, lock) =>
            {
                Verdict::Wait(wait)
            }
            _ => verdict,
        }
    }

    /// Places C and the lock on one chain; another chain is the divergence. The
    /// lock's block and what it waits for, while a header is missing.
    fn check_lock(&self) -> Option<(B256, n42_consensus::committed_head::Wait)> {
        let Marker::Committed { hash, view } = self.marker() else {
            return None;
        };
        let lock = locked(&self.lock)
            .as_ref()
            .map(|lock| (hash, lock.view, lock.block_hash))?;
        if lock.2 == hash || *locked(&self.lock_placed) == Some(lock) {
            return None;
        }
        match self.against_lock(view, hash) {
            Verdict::Allow => *locked(&self.lock_placed) = Some(lock),
            Verdict::Refuse(_) => self.record_lock_conflict(view, hash),
            Verdict::Wait(wait) => return Some((lock.2, wait)),
        }
        None
    }

    fn record_lock_conflict(&self, view: u64, block: B256) {
        let lock = locked(&self.lock).clone();
        if let Some(lock) = lock {
            let reason = if lock.view == view {
                "two_blocks_in_one_view"
            } else {
                "lock_on_another_chain"
            };
            self.record_conflict(block, view, &lock, reason);
        }
    }

    /// Notes a verified commit as known: the lock follows the highest one. Another
    /// block than the lock's in the lock's view is the fork alarm, with or without
    /// headers.
    fn note_known(&self, qc: &QuorumCertificate) {
        {
            let mut known = locked(&self.known);
            if known.as_ref().is_none_or(|known| known.view < qc.view) {
                *known = Some(qc.clone());
            }
        }
        let fork = locked(&self.lock)
            .as_ref()
            .is_some_and(|lock| lock.view == qc.view && lock.block_hash != qc.block_hash);
        if fork {
            self.record_lock_conflict(qc.view, qc.block_hash);
        }
    }

    /// The verified commit of `view` that is known or waits.
    fn commit_in_view(&self, view: u64) -> Option<B256> {
        let waiting = self
            .pending_map()
            .get(&view)
            .map(|entry| entry.qc.block_hash);
        waiting.or_else(|| {
            locked(&self.known)
                .as_ref()
                .filter(|known| known.view == view)
                .map(|known| known.block_hash)
        })
    }

    /// Looks for CommitQCs in the headers of the newest block and of the lock's
    /// block, down to the known commit: they are always among the sources. At
    /// most [`WALK_BUDGET`] headers a call for each. What verifies above the
    /// known commit is offered.
    fn look_at_headers(&self) {
        if self.reseed.is_none() || matches!(self.marker(), Marker::Diverged { .. }) {
            return;
        }
        {
            let mut at = locked(&self.looked_at);
            let wanted = self.wants_commit();
            if !wanted && at.is_some_and(|at| at.elapsed() < self.look_every) {
                return;
            }
            *at = Some(std::time::Instant::now());
        }
        for start in self.looked_from() {
            self.scan(start);
        }
    }

    fn looked_from(&self) -> Vec<B256> {
        let lock = locked(&self.lock).as_ref().map(|lock| lock.block_hash);
        let mut from: Vec<B256> = (*locked(&self.newest)).into_iter().chain(lock).collect();
        from.dedup();
        from
    }

    fn scan(&self, start: B256) {
        let Some((identity, set)) = &self.reseed else {
            return;
        };
        let mut scans = locked(&self.scans);
        let mut scan = scans
            .iter()
            .find(|scan| scan.start == start)
            .copied()
            .unwrap_or(HeaderScan {
                start,
                at: start,
                done: false,
            });
        let mut found = Vec::new();
        for _ in 0..WALK_BUDGET {
            if let Some(other) = scans.iter().find(|other| other.start == scan.at) {
                (scan.at, scan.done) = (other.at, other.done);
            }
            let known = match (locked(&self.known).as_ref(), self.marker()) {
                (Some(qc), _) => Some((qc.view, qc.block_hash)),
                (None, Marker::Committed { hash, view }) => Some((view, hash)),
                _ => None,
            };
            let floor = known.map_or(0, |(_, hash)| self.height_of(hash).unwrap_or(0));
            let Some(link) = self.links.link(scan.at) else {
                break;
            };
            scan.done |= link.height <= floor || known.is_some_and(|(_, hash)| hash == scan.at);
            if scan.done {
                break;
            }
            if let Some(qc) = self.links.embedded_qc(scan.at)
                && known.is_none_or(|(view, _)| qc.view > view)
                && let Ok(qc) = verified_embedded(qc, *identity, set)
            {
                self.note_known(&qc);
                found.push(qc);
            }
            scan.at = link.parent;
        }
        scans.retain(|scan| scan.start != start);
        scans.insert(0, scan);
        scans.truncate(4);
        drop(scans);
        for qc in found {
            tracing::info!(
                target: "n42::cl::committed_head",
                block = %qc.block_hash,
                view = qc.view,
                from = %start,
                "commit found in a stored header (ruling 60)"
            );
            self.offer_commit(&qc);
        }
    }

    /// Offers the CommitQC in the header of `block`, whether or not the block it
    /// names is here. One at or below the known commit's view counts only as a
    /// second block in the view of a commit or a lock held here.
    fn offer_carried(&self, block: B256) {
        let Some((identity, set)) = &self.reseed else {
            return;
        };
        let Some(qc) = self.links.embedded_qc(block) else {
            return;
        };
        let known = self.known_commit();
        let highest = known.as_ref().map_or(0, |known| known.view);
        let second = |held: Option<(u64, B256)>| {
            held.is_some_and(|(view, block)| view == qc.view && block != qc.block_hash)
        };
        let head = match self.marker() {
            Marker::Committed { hash, view } => Some((view, hash)),
            _ => None,
        };
        let lock = locked(&self.lock)
            .as_ref()
            .map(|lock| (lock.view, lock.block_hash));
        let waiting = self.commit_in_view(qc.view).map(|block| (qc.view, block));
        let new = qc.view > highest.max(self.committed_view().unwrap_or(0));
        if !(new || second(head) || second(lock) || second(waiting)) {
            return;
        }
        let Ok(qc) = verified_embedded(qc, *identity, set) else {
            return;
        };
        match known {
            Some(known) if known.view == qc.view && known.block_hash != qc.block_hash => {
                self.note_fork(&known, &qc);
            }
            _ => self.offer_commit(&qc),
        }
    }

    /// Walks from the store's head `start` down to height 0 or to a header with a
    /// CommitQC: at most [`WALK_BUDGET`] headers a call, resumed by the next one.
    /// A walk that reaches the start of the last one goes on where that one
    /// stopped, so a new block on a decided chain costs one step.
    fn walk_to_genesis(&self, start: B256) -> WalkEnd {
        use n42_consensus::committed_head::Wait as W;
        let mut last = locked(&self.store_walk);
        let (mut block, mut height) = match self.links.link(start) {
            Some(link) => (start, link.height),
            None => return WalkEnd::Wait(W::MissingLink),
        };
        let mut budget = WALK_BUDGET;
        let end = loop {
            if let Some(walk) = last.take_if(|walk| walk.start == block) {
                (block, height) = (walk.block, walk.height);
            }
            if height == 0 {
                break WalkEnd::Zero(block);
            }
            if budget == 0 {
                break WalkEnd::Wait(W::WalkTooLong);
            }
            if self.links.embedded_qc(block).is_some() {
                break WalkEnd::Carrier(block);
            }
            match self.links.link(block) {
                Some(link) if link.height == height => block = link.parent,
                _ => break WalkEnd::Wait(W::MissingLink),
            }
            height -= 1;
            budget -= 1;
        };
        *last = Some(GenesisWalk {
            start,
            block,
            height,
        });
        end
    }

    /// Whether `block` stands above C's height (both links known).
    fn above_c(&self, block: B256) -> bool {
        let Marker::Committed { hash, .. } = self.marker() else {
            return false;
        };
        match (self.links.link(block), self.links.link(hash)) {
            (Some(block), Some(head)) => block.height > head.height,
            _ => false,
        }
    }

    /// The relation of a verified commit to C now: at or below C's height
    /// it must be C's ancestor, above it its ancestor at C's height must be
    /// C. The walk has no total bound; it spends at most `budget` headers,
    /// stops on a missing or inconsistent link, and leaves `cursor` where it
    /// stopped (a wait), to be resumed while C is the same block.
    fn relation(
        &self,
        qc: &QuorumCertificate,
        cursor: &mut Option<WalkCursor>,
        budget: &mut u64,
    ) -> Verdict {
        match self.marker() {
            Marker::Committed { hash, .. } => self.relation_to(hash, qc, None, cursor, budget),
            marker => n42_consensus::committed_head::verdict(
                marker,
                &self.links,
                qc.block_hash,
                None,
                self.max_walk,
            ),
        }
    }

    /// [`Self::relation`] to the committed block `head`. `known_height` is the
    /// commit's when its header is missing: at or below `head` that is enough.
    fn relation_to(
        &self,
        head: B256,
        qc: &QuorumCertificate,
        known_height: Option<u64>,
        cursor: &mut Option<WalkCursor>,
        budget: &mut u64,
    ) -> Verdict {
        use n42_consensus::committed_head::{Refuse as R, Wait as W};
        if qc.block_hash == head {
            *cursor = None;
            return Verdict::Allow;
        }
        let Some(head_height) = self.links.link(head).map(|link| link.height) else {
            return Verdict::Wait(W::HeadUnknown);
        };
        let link = self.links.link(qc.block_hash);
        // At or below C: walk down from C to the commit's height (it must be
        // there). Above: walk down from the commit to C's height (C must be).
        let (start, start_height, target, want, refuse) =
            match (link.map_or(known_height, |link| Some(link.height)), link) {
                (Some(height), _) if height <= head_height => (
                    head,
                    head_height,
                    height,
                    qc.block_hash,
                    R::NotAncestorOfHead,
                ),
                (_, Some(link)) => (
                    link.parent,
                    link.height - 1,
                    head_height,
                    head,
                    R::ConflictsWithHead,
                ),
                (_, None) => return Verdict::Wait(W::MissingLink),
            };
        let (mut block, mut height) = match *cursor {
            Some(at) if at.height >= target && at.height <= start_height => (at.block, at.height),
            _ => (start, start_height),
        };
        while height > target {
            let next = if *budget == 0 {
                Err(W::WalkTooLong)
            } else {
                match self.links.link(block) {
                    Some(link) if link.height == height => Ok(link.parent),
                    // A header whose height disagrees with its child's is
                    // not a link the walk can trust.
                    _ => Err(W::MissingLink),
                }
            };
            match next {
                Ok(parent) => {
                    block = parent;
                    height -= 1;
                    *budget -= 1;
                }
                Err(wait) => {
                    *cursor = Some(WalkCursor { block, height });
                    return Verdict::Wait(wait);
                }
            }
        }
        *cursor = None;
        if block == want {
            Verdict::Allow
        } else {
            Verdict::Refuse(refuse)
        }
    }

    /// A waiting commit whose header is missing, and C has moved past it: when
    /// it is not on the way from C down to the C it was first held against, it is
    /// on another chain. Its header and those below it decide; votes wait for
    /// that.
    fn check_suspect(&self, qc: &QuorumCertificate) {
        let base = self
            .pending_map()
            .get(&qc.view)
            .and_then(|entry| entry.base);
        let (Marker::Committed { hash, view }, Some(base)) = (self.marker(), base) else {
            return;
        };
        if hash == base || view <= qc.view {
            return;
        }
        let (Some(top), Some(low)) = (self.height_of(hash), self.height_of(base)) else {
            return;
        };
        if low > top {
            return;
        }
        // Every header on that way is here, and this commit's is not.
        if self.descend(hash, top, low, None).is_ok()
            && let Some(entry) = self.pending_map().get_mut(&qc.view)
            && !std::mem::replace(&mut entry.suspect, true)
        {
            tracing::error!(
                target: "n42::cl::committed_head",
                view = qc.view,
                block_hash = %qc.block_hash,
                head = %hash,
                "a verified commit is not on the committed head's chain: votes wait for its \
                 header, which decides (ruling 60)"
            );
        }
    }

    /// Goes on placing the start's other sources against C: at most
    /// [`WALK_BUDGET`] headers a call, and as many again for each check with no
    /// turn yet or stopped at a missing header. With `waiting_only` just those
    /// get a turn. The end of each check is one log line with its headers and
    /// result; a stop at a missing header is one too, once a minute, and the
    /// check goes on when the header is here. A source on another chain records
    /// the divergence, which stops voting at once. Returns the checks that
    /// ended.
    fn check_below(&self, waiting_only: bool) -> Vec<(SeedSource, u64, Verdict)> {
        use n42_consensus::committed_head::Wait as W;
        let mut shared = WALK_BUDGET;
        let mut ended = Vec::new();
        let mut conflict = None;
        locked(&self.below).retain_mut(|check| {
            if waiting_only && !check.waiting {
                return true;
            }
            if check.suspect && self.links.link(check.qc.block_hash).is_none() {
                return true;
            }
            let head = match (check.head, self.marker()) {
                (Some(head), _) => head,
                (None, Marker::Committed { hash, .. }) => *check.head.insert(hash),
                _ => return true,
            };
            let mut own = WALK_BUDGET;
            let budget = if check.waiting { &mut own } else { &mut shared };
            let before = *budget;
            let height = self
                .anchor_height
                .filter(|_| check.source == SeedSource::Cp1Anchor);
            let result = self.relation_to(head, &check.qc, height, &mut check.cursor, budget);
            check.headers += before - *budget;
            // The record's height is no proof: only the header's own is one.
            let by_record = matches!(result, Verdict::Refuse(_))
                && self.links.link(check.qc.block_hash).is_none();
            let result = if by_record {
                Verdict::Wait(W::MissingLink)
            } else {
                result
            };
            if by_record && !check.suspect {
                tracing::error!(
                    target: "n42::cl::committed_head",
                    view = check.qc.view,
                    block_hash = %check.qc.block_hash,
                    recorded_height = ?height,
                    "another block is at the height the CP1 anchor record names: votes wait for \
                     the anchor's header, which decides (ruling 60)"
                );
            }
            // Held until it is decided, also while the walk goes on.
            check.suspect = by_record || (check.suspect && matches!(result, Verdict::Wait(_)));
            check.waiting = matches!(result, Verdict::Wait(W::HeadUnknown | W::MissingLink));
            if let Verdict::Wait(_) = result {
                let minute = std::time::Duration::from_secs(60);
                if check.waiting && check.stopped_at.is_none_or(|at| at.elapsed() >= minute) {
                    check.stopped_at = Some(std::time::Instant::now());
                    tracing::warn!(
                        target: "n42::cl::committed_head",
                        source = check.source.label(),
                        view = check.qc.view,
                        block_hash = %check.qc.block_hash,
                        headers = check.headers,
                        result = "missing_header",
                        missing = ?self.below_gap(check).map(|(block, _)| block),
                        "check of a lower start source stopped: it goes on when the header is here"
                    );
                }
                return true;
            }
            tracing::info!(
                target: "n42::cl::committed_head",
                source = check.source.label(),
                view = check.qc.view,
                block_hash = %check.qc.block_hash,
                headers = check.headers,
                result = if result == Verdict::Allow { "same_chain" } else { "other_chain" },
                "check of a lower start source done"
            );
            ended.push((check.source, check.headers, result));
            if result != Verdict::Allow {
                conflict = Some((check.qc.clone(), result.label()));
            }
            false
        });
        if let Some((qc, reason)) = conflict {
            self.record_divergence(&qc, reason);
        }
        ended
    }

    /// The header a stopped check waits for, with its certified view (0: not
    /// known).
    fn below_gap(&self, check: &BelowCheck) -> Option<(B256, u64)> {
        let at = check.cursor.map(|cursor| (cursor.block, 0));
        [
            Some((check.head?, 0)),
            at,
            Some((check.qc.block_hash, check.qc.view)),
        ]
        .into_iter()
        .flatten()
        .find(|(block, _)| self.links.link(*block).is_none())
    }

    /// The start's verified sources other than C, which is the highest of them
    /// (ruling 60). None holds a vote, however far below C it lies: each is
    /// placed against C [`WALK_BUDGET`] headers at a time, now and with the
    /// re-decides, and records the divergence when it is on another chain. A
    /// first turn that finds a header missing is taken again before every
    /// verdict. With no C yet they wait for the first one.
    pub fn with_seed_sources(self, sources: Vec<(SeedSource, QuorumCertificate)>) -> Self {
        *locked(&self.below) = sources
            .into_iter()
            .map(|(source, qc)| BelowCheck {
                source,
                qc,
                head: None,
                cursor: None,
                headers: 0,
                waiting: true,
                stopped_at: None,
                suspect: false,
            })
            .collect();
        self.check_below(true);
        for check in locked(&self.below).iter() {
            tracing::info!(
                target: "n42::cl::committed_head",
                source = check.source.label(),
                view = check.qc.view,
                block_hash = %check.qc.block_hash,
                headers = check.headers,
                "a lower start source is still being checked against the committed head \
                 (votes do not wait for it)"
            );
        }
        self
    }

    /// [`AnchorRecord::height`] of the start.
    pub fn with_anchor_height(mut self, height: Option<u64>) -> Self {
        self.anchor_height = height;
        self
    }

    /// What the start knows beside C: C's certificate, which the lock follows,
    /// and the stored head, whose headers are looked through to their end.
    pub fn with_start(self, commit: Option<QuorumCertificate>, head: Option<B256>) -> Self {
        if let Some(qc) = &commit {
            self.note_known(qc);
        }
        *locked(&self.newest) = head;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_real_interval(mut self) -> Self {
        self.redecide_every = REDECIDE_EVERY;
        self
    }
}

/// The links with the resolver's kept walks: a long way down is gone through over
/// several calls.
struct Walked<'a, L>(&'a MarkerResolver<L>);

impl<L: ChainView + EmbeddedQcs + Send + Sync> ChainView for Walked<'_, L> {
    fn link(&self, block: B256) -> Option<Link> {
        self.0.links.link(block)
    }

    fn ancestor(
        &self,
        block: B256,
        height: u64,
        target: u64,
        _: u64,
    ) -> Result<B256, n42_consensus::committed_head::Wait> {
        self.0
            .descend(block, height, target, None)
            .map_err(|(wait, _)| wait)
    }
}

impl<L: ChainView + EmbeddedQcs + Send + Sync> CommittedHeadResolver for MarkerResolver<L> {
    fn verdict(&self, block: B256, parent: Option<B256>) -> Verdict {
        self.check_below(true);
        if let Some(wait) = self.check_genesis_against_store() {
            return wait;
        }
        let lock = self.check_lock();
        self.log_divergence_each_minute();
        let verdict = n42_consensus::committed_head::verdict(
            self.marker(),
            &Walked(self),
            block,
            parent,
            self.max_walk,
        );
        self.hold_for_lock(self.settle(verdict, block, parent), block, parent, lock)
    }

    fn child_verdict(&self, parent: B256) -> Verdict {
        self.check_below(true);
        if let Some(wait) = self.check_genesis_against_store() {
            return wait;
        }
        let lock = self.check_lock();
        self.log_divergence_each_minute();
        let verdict = n42_consensus::committed_head::child_verdict(
            self.marker(),
            &Walked(self),
            parent,
            self.max_walk,
        );
        self.hold_for_lock(self.settle(verdict, parent, None), parent, None, lock)
    }

    /// Before the marker is written for a verified commit: does it extend C
    /// (design point 3)?
    ///
    /// - Extends: the marker is written, then [`Self::advance`]. With no C yet
    ///   the commit is placed against the lock ([`Self::against_lock`]).
    /// - Conflict (another block at C's height, or not C's descendant):
    ///   divergence evidence. The persistent flag is written first (both
    ///   hashes, heights, views and the CommitQC); the marker is NOT
    ///   overwritten, so C stays; the resolver turns [`Marker::Diverged`].
    ///   A start that finds the flag comes up Diverged until an operator
    ///   removes it (delta review B).
    /// - Pending (links missing; the normal case right after a restart): the
    ///   commit is held; the marker is not written and C does not move until
    ///   [`Self::redecide_pending`] decides it (12-17 ruling). Only a decided
    ///   relation moves C; only a decided conflict writes the flag.
    fn admit_commit(&self, qc: &QuorumCertificate) -> CommitAdmission {
        let c_view = match self.marker() {
            Marker::Diverged { .. } => return CommitAdmission::Conflict,
            Marker::Committed { view, .. } => view,
            Marker::Genesis { .. } | Marker::Unavailable => {
                self.note_known(qc);
                let placed = self.pending_map().get(&qc.view).is_some_and(|entry| {
                    entry.qc.block_hash == qc.block_hash && entry.extends == Some(B256::ZERO)
                });
                if placed {
                    return CommitAdmission::Extends;
                }
                return match self.against_lock(qc.view, qc.block_hash) {
                    Verdict::Allow => CommitAdmission::Extends,
                    Verdict::Refuse(_) => {
                        self.record_lock_conflict(qc.view, qc.block_hash);
                        CommitAdmission::Conflict
                    }
                    wait => {
                        self.hold_pending(qc, Some(wait.label()), None);
                        self.after_hold()
                    }
                };
            }
        };
        self.note_known(qc);
        if self.diverged() {
            return CommitAdmission::Conflict;
        }
        if let Marker::Committed { hash, view } = self.marker()
            && view == qc.view
            && hash != qc.block_hash
        {
            self.record_divergence(qc, "two_blocks_in_one_view");
            return CommitAdmission::Conflict;
        }
        // A pending commit the last re-decide found to extend this C.
        if let (Marker::Committed { hash, .. }, Some(entry)) =
            (self.marker(), self.pending_map().get(&qc.view))
            && entry.qc.block_hash == qc.block_hash
            && entry.extends == Some(hash)
        {
            return CommitAdmission::Extends;
        }
        let mut cursor = None;
        let mut budget = WALK_BUDGET;
        match self.relation(qc, &mut cursor, &mut budget) {
            // Delta review 12-17 (b): only a commit above C's height at a
            // higher view moves C; C itself or an ancestor of C is settled
            // (C never moves down, the marker is never written below it).
            Verdict::Allow if qc.view > c_view && self.above_c(qc.block_hash) => {
                CommitAdmission::Extends
            }
            Verdict::Allow if self.above_c(qc.block_hash) => {
                self.hold_pending(qc, Some("lower_view_above_head"), None);
                CommitAdmission::Pending
            }
            Verdict::Allow => {
                self.settle_pending(qc);
                CommitAdmission::Settled
            }
            Verdict::Refuse(reason) => {
                self.record_divergence(qc, Verdict::Refuse(reason).label());
                CommitAdmission::Conflict
            }
            Verdict::Wait(reason) => {
                self.hold_pending(qc, Some(Verdict::Wait(reason).label()), cursor);
                self.after_hold()
            }
        }
    }

    /// Decides each pending commit, lowest view first, against C now: at or
    /// below C's view it must be C's ancestor (decided: dropped; conflict:
    /// divergence); above, it must extend C (decided: returned for the
    /// marker write; conflict: divergence). Undecided ones stay; they hold no
    /// vote once a higher commit is C. While no commit
    /// is known they are placed against the lock.
    fn redecide_pending(&self) -> Vec<QuorumCertificate> {
        self.look_at_headers();
        self.check_lock();
        let nothing_pending = self.pending_map().is_empty();
        if nothing_pending && locked(&self.below).is_empty() {
            return Vec::new();
        }
        self.check_below(true);
        {
            let mut at = self
                .redecided_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if at.is_some_and(|at| at.elapsed() < self.redecide_every) {
                return Vec::new();
            }
            *at = Some(std::time::Instant::now());
        }
        self.check_below(false);
        if nothing_pending {
            return Vec::new();
        }
        let entries: Vec<(QuorumCertificate, Option<WalkCursor>)> = self
            .pending_map()
            .values()
            .map(|p| (p.qc.clone(), p.cursor))
            .collect();
        let mut ready = Vec::new();
        let mut shared = WALK_BUDGET;
        // The highest one holds the votes: a turn of its own.
        let mut own = WALK_BUDGET;
        let highest = entries.last().map(|(qc, _)| qc.view);
        for (qc, mut cursor) in entries {
            let budget = if highest == Some(qc.view) {
                &mut own
            } else {
                &mut shared
            };
            let c_view = match self.marker() {
                Marker::Committed { view, .. } => view,
                Marker::Diverged { .. } => break,
                Marker::Genesis { .. } | Marker::Unavailable => {
                    let verdict = self.against_lock(qc.view, qc.block_hash);
                    match verdict {
                        Verdict::Allow => {
                            if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                                entry.extends = Some(B256::ZERO);
                            }
                            ready.push(qc);
                        }
                        Verdict::Refuse(_) => {
                            self.record_lock_conflict(qc.view, qc.block_hash);
                            break;
                        }
                        Verdict::Wait(_) => {
                            if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                                entry.reason = verdict.label();
                            }
                        }
                    }
                    continue;
                }
            };
            let verdict = self.relation(&qc, &mut cursor, budget);
            if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                entry.cursor = cursor;
                if matches!(verdict, Verdict::Wait(_)) {
                    entry.reason = verdict.label();
                }
            }
            match verdict {
                Verdict::Allow if !self.above_c(qc.block_hash) => self.settle_pending(&qc),
                // On C's chain above C, certified in a lower view: kept, since
                // it is neither C nor its ancestor.
                Verdict::Allow if qc.view <= c_view => {
                    if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                        entry.suspect = false;
                    }
                }
                Verdict::Allow => {
                    if let (Marker::Committed { hash, .. }, Some(entry)) =
                        (self.marker(), self.pending_map().get_mut(&qc.view))
                    {
                        entry.extends = Some(hash);
                    }
                    ready.push(qc)
                }
                Verdict::Refuse(reason) => {
                    self.record_divergence(&qc, Verdict::Refuse(reason).label());
                    let mut pending = self.pending_map();
                    pending.remove(&qc.view);
                    self.set_pending_gauge(&pending);
                    break;
                }
                Verdict::Wait(_) if self.links.link(qc.block_hash).is_none() => {
                    self.check_suspect(&qc);
                }
                Verdict::Wait(_) => {}
            }
        }
        self.tell_waiting(&ready);
        ready
    }

    fn note_lock(&self, lock: &QuorumCertificate) {
        {
            let mut held = locked(&self.lock);
            if lock.view == 0 {
                *held = None;
                return;
            }
            if held
                .as_ref()
                .is_some_and(|held| (held.view, held.block_hash) == (lock.view, lock.block_hash))
            {
                return;
            }
            *held = Some(lock.clone());
        }
        if let Some(commit) = self.commit_in_view(lock.view)
            && commit != lock.block_hash
        {
            self.record_lock_conflict(lock.view, commit);
        }
    }

    fn enforced(&self) -> bool {
        true
    }

    fn wants_commit(&self) -> bool {
        match self.marker() {
            Marker::Unavailable => true,
            Marker::Genesis { .. } => self
                .genesis_waits
                .load(std::sync::atomic::Ordering::Relaxed),
            _ => false,
        }
    }

    fn offer_commit(&self, qc: &QuorumCertificate) {
        match self.marker() {
            Marker::Diverged { .. } => return,
            Marker::Committed { hash, .. } if hash == qc.block_hash => return,
            Marker::Committed { view, .. } if view == qc.view => {
                self.record_divergence(qc, "two_blocks_in_one_view");
                return;
            }
            _ => {}
        }
        if locked(&self.settled).contains(&(qc.view, qc.block_hash)) {
            return;
        }
        self.note_known(qc);
        if self.diverged() {
            return;
        }
        self.hold_pending(qc, None, None);
        // Decided at once, whatever the interval.
        *locked(&self.redecided_at) = None;
    }

    fn known_commit(&self) -> Option<QuorumCertificate> {
        locked(&self.known).clone()
    }

    fn note_fork(&self, held: &QuorumCertificate, other: &QuorumCertificate) {
        self.record_conflict(held.block_hash, held.view, other, "two_blocks_in_one_view");
    }

    fn divergence_durable(&self) -> bool {
        self.write_flag_if_unwritten()
    }

    fn diverged(&self) -> bool {
        matches!(self.marker(), Marker::Diverged { .. })
    }

    fn pending_commits(&self) -> usize {
        self.pending_map().len()
    }

    fn committed_view(&self) -> Option<u64> {
        match self.marker() {
            Marker::Committed { view, .. } => Some(view),
            _ => None,
        }
    }

    /// C advanced to a block this node committed: [`Self::admit_commit`]
    /// admitted it and the marker was written. Monotone by view; Diverged
    /// stays.
    fn advance(&self, hash: B256, view: u64) {
        match self.marker() {
            Marker::Diverged { .. } => {}
            Marker::Committed { view: at, .. } if at >= view => {}
            // C never moves to a lower height (delta review 12-17 (b)).
            Marker::Committed { hash: head, .. }
                if matches!(
                    (self.links.link(hash), self.links.link(head)),
                    (Some(new), Some(old)) if new.height < old.height
                ) => {}
            _ => {
                self.set(Marker::Committed { hash, view });
                // The lower ones are placed against it before the next vote.
                *locked(&self.redecided_at) = None;
            }
        }
        self.note_settled(view, hash);
        // The commit written at `view` is decided; lower pending ones are
        // decided against the new C by the next redecide (ancestors of C).
        let mut pending = self.pending_map();
        if pending.remove(&view).is_some() {
            self.set_pending_gauge(&pending);
        }
    }

    /// Second review, findings 1 and 5: the headers from a newly known block down
    /// may carry a higher commit than the one known. With no C they are looked
    /// at now, else with the next re-decide.
    fn note_block(&self, hash: B256) {
        let Some(link) = self.links.link(hash) else {
            return;
        };
        {
            let mut newest = locked(&self.newest);
            let height = (*newest).and_then(|block| self.height_of(block));
            if height.is_none_or(|height| height < link.height) {
                *newest = Some(hash);
            }
        }
        if matches!(self.marker(), Marker::Genesis { .. } | Marker::Unavailable) {
            self.scan(hash);
        } else {
            self.offer_carried(hash);
        }
    }

    fn missing_link(&self, block: B256, parent: Option<B256>) -> Option<(B256, u64)> {
        // Under Genesis the store's own chain comes first (this also takes its
        // walk one turn further).
        if self.check_genesis_against_store()
            == Some(Verdict::Wait(
                n42_consensus::committed_head::Wait::MissingLink,
            ))
        {
            let (_, head) = self.store_head.as_ref()?()?;
            let gap = locked(&self.store_walk).filter(|walk| walk.start == head);
            let at = gap.map_or(head, |walk| walk.block);
            return self.links.link(at).is_none().then_some((at, 0));
        }
        let floor = match self.marker() {
            Marker::Genesis { .. } => Some(0),
            Marker::Committed { hash, view } => match self.links.link(hash) {
                Some(link) => Some(link.height),
                None => return Some((hash, view)),
            },
            Marker::Unavailable => None,
            Marker::Diverged { .. } => return None,
        };
        let unplaced = self.unplaced();
        if let Some((view, hash)) = unplaced
            && self.height_of(hash).is_none()
        {
            return Some((hash, view));
        }
        if block != B256::ZERO {
            let start = match self.links.link(block) {
                Some(_) => block,
                None => parent.unwrap_or(block),
            };
            return self.gap(start, floor?, None).map(|block| (block, 0));
        }
        let lock = locked(&self.lock)
            .as_ref()
            .map(|lock| (lock.block_hash, lock.view));
        if let Some((_, hash)) = unplaced {
            let gap = match (floor, lock) {
                (Some(floor), _) => self.gap(hash, floor, None),
                (None, Some((lock, _))) => {
                    self.gap(lock, self.height_of(hash).unwrap_or(0), Some(hash))
                }
                (None, None) => None,
            };
            if let Some(gap) = gap {
                let view = lock.filter(|(lock, _)| *lock == gap);
                return Some((gap, view.map_or(0, |(_, view)| view)));
            }
        }
        // The lower ones without a header, or without one that decides a suspect,
        // in turn.
        let waiting: Vec<_> = self
            .pending_map()
            .values()
            .map(|entry| (entry.qc.view, entry.qc.block_hash, entry.suspect))
            .collect();
        let lower: Vec<_> = waiting
            .into_iter()
            .filter_map(|(view, hash, suspect)| {
                if self.links.link(hash).is_none() {
                    return Some((view, hash));
                }
                let gap = suspect.then(|| self.gap_to_c(hash)).flatten();
                gap.map(|gap| (0, gap))
            })
            .collect();
        if !lower.is_empty() {
            let turn = self
                .asked
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Every other turn goes to the start's sources below.
            if turn.is_multiple_of(2) {
                let (view, hash) = lower[(turn / 2) % lower.len()];
                return Some((hash, view));
            }
        }
        let below = locked(&self.below)
            .iter()
            .filter(|check| check.waiting)
            .find_map(|check| self.below_gap(check));
        if below.is_some() {
            return below;
        }
        // Headers that may carry a commit nobody has named yet.
        let from = self.looked_from();
        locked(&self.scans)
            .iter()
            .filter(|scan| !scan.done && from.contains(&scan.start))
            .find(|scan| self.links.link(scan.at).is_none())
            .map(|scan| {
                let lock = lock.filter(|(lock, _)| *lock == scan.at);
                (scan.at, lock.map_or(0, |(_, view)| view))
            })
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

/// The CP1 anchor as the start reads it from its record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorRecord {
    /// The anchor block's height and the QC's view, when the record can be read.
    pub height: Option<u64>,
    pub view: Option<u64>,
    /// `Err` when the record or its QC cannot be read.
    pub qc: Result<QuorumCertificate, String>,
}

impl From<QuorumCertificate> for AnchorRecord {
    fn from(qc: QuorumCertificate) -> Self {
        Self {
            height: None,
            view: Some(qc.view),
            qc: Ok(qc),
        }
    }
}

/// What a start knows before C is seeded. Every certificate is unverified
/// here; [`seed_marker`] verifies each one.
#[derive(Clone, Debug, Default)]
pub struct SeedInputs {
    /// `committed_head.bin`: `Err` when unreadable.
    pub marker: Option<Result<QuorumCertificate, String>>,
    /// The consensus snapshot's `last_committed_qc`.
    pub snapshot_commit: Option<QuorumCertificate>,
    /// `locked_qc.bin`; counts only when it verifies in the commit domain.
    pub lock: Option<QuorumCertificate>,
    /// The CP1 anchor of this chain.
    pub cp1_anchor: Option<AnchorRecord>,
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
    /// The verified CommitQC sources other than C, for
    /// [`MarkerResolver::with_seed_sources`] (12-17 ruling, condition 1).
    pub others: Vec<(SeedSource, QuorumCertificate)>,
    /// C's certificate.
    pub commit: Option<QuorumCertificate>,
}

/// `qc` in its native form, when it verifies as a CommitQC of `validator_set`.
fn verified_embedded(
    qc: n42_network::h2_wire::H2QuorumCertificate,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
) -> Result<QuorumCertificate, String> {
    match crate::h2_finality::verify_h2_v4_sync_anchor(&qc, identity, validator_set) {
        crate::h2_finality::H2V4AnchorVerdict::Verified => {
            n42_network::quorum_certificate_from_h2(qc).map_err(|error| error.to_string())
        }
        verdict => Err(format!("{verdict:?}")),
    }
}

/// The highest CommitQC that verifies in a header on the hash-linked walk down
/// from `head` (at most [`MAX_WALK`] headers; the resolver goes on from there).
/// When its block is not on that walk, the highest one whose block is follows it:
/// the two are then checked against each other. Lower ones cost no BLS work.
fn embedded_commits<C: ChainView + EmbeddedQcs + ?Sized>(
    chain: &C,
    head: B256,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
    skipped: &mut Vec<(SeedSource, String)>,
) -> Vec<QuorumCertificate> {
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
    let mut found: Vec<QuorumCertificate> = Vec::new();
    for qc in carried {
        let placed = on_walk.contains(&qc.block_hash);
        if !found.is_empty() && !placed {
            continue;
        }
        match verified_embedded(qc, identity, validator_set) {
            Ok(qc) => found.push(qc),
            Err(error) => {
                skipped.push((SeedSource::EmbeddedHeaderQc, error));
                continue;
            }
        }
        if placed {
            break;
        }
    }
    found
}

/// Whether the chain below `head` leads to `genesis` with no CommitQC in its
/// headers, as far as [`MAX_WALK`] of them, or those that are here, show. The
/// resolver walks the rest from the store head and waits until it is through.
fn may_stand_on_genesis<C: ChainView + EmbeddedQcs>(chain: &C, head: B256, genesis: B256) -> bool {
    let mut block = head;
    for _ in 0..MAX_WALK {
        match chain.link(block) {
            Some(link) if link.height > 0 && chain.embedded_qc(block).is_none() => {
                if link.height == 1 {
                    return link.parent == genesis;
                }
                block = link.parent;
            }
            Some(_) => return false,
            None => {
                tracing::warn!(
                    target: "n42::cl::committed_head",
                    %block,
                    stored_head = %head,
                    "no commit is known and a header below the stored head is missing: votes \
                     wait until the chain is known down to genesis or a commit (ruling 60)"
                );
                return true;
            }
        }
    }
    true
}

/// devlog-283 step 2c: C at start, read-only (the marker file is written by
/// the first commit of this run, never by the seed).
///
/// C is the highest candidate that verifies as a CommitQC: commit domain,
/// zero changes hash, a quorum of `validator_set` (Profile 1: the genesis
/// set). Candidates: the marker, the snapshot's last CommitQC, the lock
/// (only in the commit domain: a Round-1 lock never stands in), the CP1
/// anchor, and the QCs embedded in headers on the hash-linked walks down from
/// the stored head and from the lock's block. C is the block a QC certifies,
/// never the header carrying it.
///
/// A candidate that cannot be read or does not verify is an ERROR line and no
/// more beside one that verifies (ruling 60, amendment 1). Alone it is not an
/// absent one: the marker is then unavailable, votes wait and the peers are
/// asked for a commit.
///
/// No candidate: genesis when there is no marker, no snapshot commit and no
/// anchor, and the stored head is genesis or leads down to it with no CommitQC
/// in its headers. A missing header proves nothing: the resolver waits for it
/// and goes on.
pub fn seed_marker<C: ChainView + EmbeddedQcs>(
    inputs: &SeedInputs,
    chain: &C,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
) -> Seed {
    let profile = ConsensusSigningProfile::H2V4(identity);
    let mut skipped = Vec::new();
    let mut verified: Vec<(SeedSource, QuorumCertificate)> = Vec::new();
    let mut check = |source: SeedSource, qc: &QuorumCertificate, skipped: &mut Vec<_>| {
        match verify_commit_qc_with_profile(qc, validator_set, &B256::ZERO, profile) {
            Ok(()) => verified.push((source, qc.clone())),
            Err(error) => skipped.push((source, error.to_string())),
        }
    };
    match &inputs.marker {
        Some(Ok(qc)) => check(SeedSource::Marker, qc, &mut skipped),
        Some(Err(error)) => skipped.push((SeedSource::Marker, error.clone())),
        None => {}
    }
    if let Some(qc) = &inputs.snapshot_commit {
        check(SeedSource::SnapshotCommit, qc, &mut skipped);
    }
    // Both name a commit; a lock need not, and is none in the Round-1 domain.
    let mut unreadable: Vec<(SeedSource, String)> = skipped.clone();
    if let Some(qc) = &inputs.lock {
        check(SeedSource::CommitDomainLock, qc, &mut skipped);
    }
    if let Some(anchor) = &inputs.cp1_anchor {
        let before = skipped.len();
        match &anchor.qc {
            Ok(qc) => check(SeedSource::Cp1Anchor, qc, &mut skipped),
            Err(error) => skipped.push((SeedSource::Cp1Anchor, error.clone())),
        }
        unreadable.extend_from_slice(&skipped[before..]);
    }
    let lock = inputs.lock.as_ref().filter(|qc| qc.view > 0);
    let mut heads: Vec<B256> = inputs.head.into_iter().collect();
    heads.extend(lock.map(|qc| qc.block_hash));
    heads.dedup();
    for head in heads {
        for qc in embedded_commits(chain, head, identity, validator_set, &mut skipped) {
            if !verified.iter().any(|(source, known)| {
                *source == SeedSource::EmbeddedHeaderQc
                    && (known.view, known.block_hash) == (qc.view, qc.block_hash)
            }) {
                verified.push((SeedSource::EmbeddedHeaderQc, qc));
            }
        }
    }
    // Ruling 60: the highest source that verified just now is C; the marker is
    // one of them and may be behind. The others go to the resolver, which
    // checks them against C.
    let mut best: Option<(u64, B256, SeedSource)> = None;
    for (source, qc) in &verified {
        if best.is_none_or(|(at, _, _)| qc.view > at) {
            best = Some((qc.view, qc.block_hash, *source));
        }
    }
    for (source, reason) in &unreadable {
        tracing::error!(
            target: "n42::cl::committed_head",
            source = source.label(),
            %reason,
            anchor_view = ?inputs.cp1_anchor.as_ref().and_then(|anchor| anchor.view),
            other_commit = ?best.map(|(view, block, _)| (view, block)),
            "a commit source of this start cannot be read or does not verify; votes wait only \
             while no other one does (ruling 60)"
        );
    }
    let commit = best.and_then(|(view, block, source)| {
        verified
            .iter()
            .find(|(at, qc)| (*at, qc.view, qc.block_hash) == (source, view, block))
            .map(|(_, qc)| qc.clone())
    });
    let others: Vec<(SeedSource, QuorumCertificate)> = verified
        .into_iter()
        .filter(|(source, qc)| {
            best.is_none_or(|(view, block, chosen)| {
                !(*source == chosen && qc.view == view && qc.block_hash == block)
            })
        })
        .collect();
    let no_commit_named = unreadable.is_empty()
        && match inputs.head {
            Some(head) => may_stand_on_genesis(chain, head, identity.genesis_hash),
            None => !inputs.chain_has_blocks,
        };
    let seed = match best {
        Some((view, hash, source)) => Seed {
            marker: Marker::Committed { hash, view },
            source: Some(source),
            skipped,
            others,
            commit,
        },
        None if no_commit_named => Seed {
            marker: Marker::Genesis {
                hash: identity.genesis_hash,
            },
            source: None,
            skipped,
            others,
            commit,
        },
        None => Seed {
            marker: Marker::Unavailable,
            source: None,
            skipped,
            others,
            commit,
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
            skipped_sources = ?seed.skipped.iter().map(|(source, why)| format!("{}: {why}", source.label())).collect::<Vec<_>>(),
            others = seed.others.len(),
            "committed head seeded at start (devlog-283)"
        ),
        (Marker::Unavailable, _) => tracing::error!(
            target: "n42::cl::committed_head",
            skipped = ?seed.skipped,
            "no verified committed head, and genesis is not known to be it: every vote and proposal waits until a commit is found or a peer sends one (devlog-283)"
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

    /// A chain of `n` headers above the parent of block 1; returns their
    /// hashes (index = height).
    fn build(store: &Store, n: u64, salt: u64) -> Vec<B256> {
        build_on(identity().genesis_hash, store, n, salt)
    }

    fn genesis() -> Marker {
        Marker::Genesis {
            hash: identity().genesis_hash,
        }
    }

    fn build_on(genesis: B256, store: &Store, n: u64, salt: u64) -> Vec<B256> {
        let mut hashes = vec![genesis];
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
        let resolver = self::resolver(store.clone(), at(&main, 8));
        assert_eq!(
            resolver.verdict(fork[12], None),
            Verdict::Wait(Wait::MissingLink)
        );
        // C's own header replaced by one at another height: C's height is
        // unknown, so what is not shown to extend it waits.
        store.put(main[8], encode(main[7], 3, 1));
        assert_eq!(resolver.verdict(main[12], None), Verdict::Allow, "by hash");
        assert_eq!(
            resolver.verdict(fork[8], None),
            Verdict::Wait(Wait::HeadUnknown)
        );
    }

    /// Coordinator condition (1): a missing header or a walk past one call's
    /// budget waits; the wait resolves when the header arrives or with the next
    /// call.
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
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
    }

    /// 12-17 ruling: a commit whose relation to C cannot be decided yet
    /// (its block's links missing) is held pending: C does not move, a block not
    /// shown to extend it waits, and when the block's header arrives the
    /// commit is decided and handed back for the marker write.
    #[test]
    fn an_undecided_commit_is_held_until_its_block_arrives() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let raw = store.remove(&main[18]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 10));
        let commit = commit_qc(30, main[20]);
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        assert_eq!(resolver.marker(), at(&main, 10), "C does not move");
        assert_eq!(resolver.pending(), vec![(30, main[20])]);
        assert_eq!(
            resolver.verdict(main[12], None),
            Verdict::Wait(Wait::PendingCommit),
            "an allow waits while a commit is pending"
        );
        let child = B256::repeat_byte(0x99);
        for (block, parent) in [(main[20], None), (child, Some(main[20]))] {
            assert_eq!(
                resolver.verdict(block, parent),
                Verdict::Allow,
                "extends it"
            );
        }
        assert!(resolver.redecide_pending().is_empty(), "still undecided");
        store.put(main[18], raw.to_vec());
        let ready = resolver.redecide_pending();
        assert_eq!(ready, vec![commit.clone()], "decided: extends C");
        // The engine writes the marker through admit_commit, then advance.
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Extends);
        resolver.advance(main[20], 30);
        assert!(resolver.pending().is_empty());
        assert_eq!(resolver.verdict(main[20], None), Verdict::Allow);
    }

    /// Second review 12-17, finding 1: C does not move while a commit is
    /// pending, so a commit more than [`MAX_WALK`] heights above C (a member
    /// back from a long outage) must still be decidable once its links are
    /// here; votes on C's chain wait until then and go after.
    #[test]
    fn a_pending_commit_beyond_the_vote_walk_bound_is_decided() {
        let store = Arc::new(Store::default());
        let top = MAX_WALK as usize + 100;
        let main = build(&store, top as u64, 1);
        let raw = store.remove(&main[top - 5]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 10));
        let commit = commit_qc(top as u64 + 50, main[top]);
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        assert!(resolver.redecide_pending().is_empty());
        store.put(main[top - 5], raw.to_vec());
        // The walk (1113 headers) spends at most WALK_BUDGET per re-decide
        // and resumes from its cursor: two re-decides.
        assert!(resolver.redecide_pending().is_empty(), "budget spent");
        assert_eq!(resolver.redecide_pending(), vec![commit.clone()]);
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Extends);
        resolver.advance(main[top], top as u64 + 50);
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
    }

    /// The cost of one re-decide at the read budget, measured on the real
    /// durable native header store (headers padded to ~0.6 KiB, page cache
    /// warm): one re-decide walks [`WALK_BUDGET`] hash-checked headers.
    /// Measured 12-17 (release, CPUs 160-191): 6.3 ms for 1024 reads
    /// (~6 us a header), 71 us for the 16-read remainder.
    #[test]
    fn redecide_cost_at_the_read_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (headers, _) =
            crate::native_header_store::NativeHeaderStore::open(dir.path().join("h.store"))
                .unwrap();
        let headers = Arc::new(headers);
        let top = 2 * WALK_BUDGET as usize + 20;
        let mut chain = vec![B256::repeat_byte(0x01)];
        for height in 1..=top {
            let raw = n42_consensus::Gov5NativeHeader::from_header(Header {
                parent_hash: chain[height - 1],
                number: height as u64,
                extra_data: vec![7u8; 480].into(),
                ..Default::default()
            })
            .encode();
            headers.append(height as u64, &raw).unwrap();
            chain.push(alloy_primitives::keccak256(&raw));
        }
        let loader = Arc::clone(&headers);
        let resolver = MarkerResolver::new(
            Marker::Committed {
                hash: chain[10],
                view: 10,
            },
            HashBoundLinks::new(move |hash: &B256| loader.get(hash).map(Arc::from)),
        );
        let commit = commit_qc(top as u64 + 5, chain[top]);
        // admit spends one budget; each re-decide spends at most one more.
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        let mut runs = Vec::new();
        loop {
            let started = std::time::Instant::now();
            let ready = resolver.redecide_pending();
            runs.push(started.elapsed());
            if !ready.is_empty() {
                break;
            }
        }
        let worst = runs.iter().max().copied().unwrap();
        println!(
            "redecide at WALK_BUDGET={WALK_BUDGET}: runs {:?}, worst {worst:?}",
            runs
        );
        assert_eq!(runs.len(), 2, "1 admit + 2 re-decides for {top} heights");
        // Timing is asserted only in an optimised build (a debug build's
        // keccak is ~70x slower; the quoted number is the release one).
        if !cfg!(debug_assertions) {
            assert!(worst < std::time::Duration::from_millis(50), "{worst:?}");
        }
    }

    /// Delta review 12-17 (blocking): at start every ready source is
    /// admitted against the C the previous one set. Marker main[20], the
    /// snapshot's commit main[25] and a commit-domain lock on fork[24]
    /// (branching at main[20]): the highest is C, and the lock conflicts with
    /// it: the divergence is recorded.
    #[test]
    fn start_sources_that_both_extend_the_start_c_but_conflict_record_the_divergence() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let mut fork = main[..=20].to_vec();
        for height in 21..=24 {
            let raw = encode(fork[height - 1], height as u64, 9);
            let hash = alloy_primitives::keccak256(&raw);
            store.put(hash, raw);
            fork.push(hash);
        }
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(20, main[20]))),
            snapshot_commit: Some(commit_qc(25, main[25])),
            lock: Some(commit_qc(24, fork[24])),
            head: Some(main[25]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!(got.marker, at(&main, 25));
        let resolver =
            MarkerResolver::new(got.marker, seed_chain(store)).with_seed_sources(got.others);
        assert!(
            matches!(resolver.marker(), Marker::Diverged { .. }),
            "{:?}",
            resolver.marker()
        );
        assert_eq!(resolver.committed_view(), None, "no marker floor raised");
    }

    /// Delta review 12-17 (blocking): when the conflicting source's header
    /// is absent, the evidence is kept, never dropped; its header then records
    /// the divergence. Votes do not wait for it (ruling 60).
    #[test]
    fn an_undecided_lower_start_source_is_kept_without_holding_votes() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let mut fork = main[..=20].to_vec();
        let mut raws = Vec::new();
        for height in 21..=24 {
            let raw = encode(fork[height - 1], height as u64, 9);
            let hash = alloy_primitives::keccak256(&raw);
            raws.push((hash, raw));
            fork.push(hash);
        }
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(20, main[20]))),
            snapshot_commit: Some(commit_qc(25, main[25])),
            lock: Some(commit_qc(24, fork[24])),
            head: Some(main[25]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_seed_sources(got.others);
        assert_eq!(resolver.marker(), at(&main, 25), "the highest is C");
        assert_eq!(resolver.pending_commits(), 0);
        assert_eq!(resolver.verdict(main[26], None), Verdict::Allow);
        assert!(resolver.redecide_pending().is_empty());
        assert_eq!(resolver.marker(), at(&main, 25), "not placed yet");
        for (hash, raw) in raws {
            store.put(hash, raw);
        }
        assert!(resolver.redecide_pending().is_empty());
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
    }

    /// Delta review 12-17 (b): a commit at a higher view of C's ancestor is
    /// settled (nothing written), a commit at or below C's view off C's
    /// chain is a conflict, and C never moves to a lower height.
    #[test]
    fn c_never_moves_down_and_a_lower_view_is_checked() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 2);
        let resolver = resolver(store.clone(), at(&main, 20));
        assert_eq!(
            resolver.admit_commit(&commit_qc(40, main[15])),
            CommitAdmission::Settled
        );
        assert_eq!(resolver.marker(), at(&main, 20));
        resolver.advance(main[15], 41);
        assert_eq!(resolver.marker(), at(&main, 20), "advance never moves down");
        assert_eq!(
            resolver.admit_commit(&commit_qc(12, fork[18])),
            CommitAdmission::Conflict,
            "a lower view is checked, not taken"
        );
    }

    /// 12-17 ruling: a pending commit whose block turns out to be on another
    /// chain is a decided conflict: the divergence is recorded then.
    #[test]
    fn a_pending_commit_on_another_chain_turns_diverged_when_its_block_arrives() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let fork = build(&store, 20, 2);
        let raw = store.remove(&fork[15]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 10));
        assert_eq!(
            resolver.admit_commit(&commit_qc(30, fork[20])),
            CommitAdmission::Pending
        );
        assert_eq!(resolver.marker(), at(&main, 10));
        store.put(fork[15], raw.to_vec());
        assert!(resolver.redecide_pending().is_empty());
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        assert!(resolver.pending().is_empty());
        assert_eq!(resolver.verdict(main[12], None).label(), "diverged");
    }

    /// 12-17 ruling: a pending commit older than a minute is an ERROR, at
    /// most once a minute; a younger one is not.
    #[test]
    fn a_long_pending_commit_is_reported_once_a_minute() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, at(&main, 10));
        let never = B256::repeat_byte(0x71);
        assert_eq!(
            resolver.admit_commit(&commit_qc(30, never)),
            CommitAdmission::Pending
        );
        assert!(
            !resolver.log_long_pending_each_minute(),
            "not before the bound"
        );
        if let Some(entry) = resolver.pending_map().get_mut(&30) {
            entry.since -= std::time::Duration::from_secs(PENDING_ALERT_SECS + 1);
        }
        assert!(resolver.log_long_pending_each_minute(), "past the bound");
        assert!(!resolver.log_long_pending_each_minute(), "once a minute");
    }

    /// A full list loses the commit below the highest, never the lowest or the
    /// highest, and no vote: what is held stays held, and what extends the
    /// highest goes on.
    #[test]
    fn a_full_list_keeps_the_lowest_and_the_highest_and_stops_no_vote() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store.clone(), at(&main, 10));
        let raw = store.remove(&main[15]).unwrap();
        // One signature serves all: the resolver gets verified ones.
        let mut commit = commit_qc(100, B256::repeat_byte(0x70));
        let last = 100 + PENDING_COMMITS_MAX as u64 + 5;
        for view in 100..=last {
            commit.view = view;
            if view == last {
                commit.block_hash = main[18];
            }
            assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        }
        assert_eq!(resolver.pending_commits(), PENDING_COMMITS_MAX);
        let held = resolver.pending();
        assert_eq!(held[0].0, 100);
        assert_eq!(held.last(), Some(&(last, main[18])));
        assert_eq!(
            resolver.verdict(main[12], None),
            Verdict::Wait(Wait::PendingCommit)
        );
        assert_eq!(resolver.verdict(main[19], None), Verdict::Allow);
        assert_eq!(resolver.marker(), at(&main, 10), "never taken as C");
        store.put(main[15], raw.to_vec());
        assert_eq!(resolver.redecide_pending(), vec![commit]);
    }

    /// A full list keeps an entry that holds every vote: the one below it goes.
    #[test]
    fn a_full_list_keeps_a_suspect_commit() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, at(&main, 10));
        let mut commit = commit_qc(100, B256::repeat_byte(0x70));
        let full = 100 + PENDING_COMMITS_MAX as u64;
        for view in 100..full {
            commit.view = view;
            resolver.offer_commit(&commit);
        }
        if let Some(entry) = resolver.pending_map().get_mut(&(full - 1)) {
            entry.suspect = true;
        }
        for view in [full, full + 1] {
            commit.view = view;
            resolver.offer_commit(&commit);
            assert_eq!(resolver.pending_commits(), PENDING_COMMITS_MAX);
        }
        let held: Vec<_> = resolver.pending().iter().map(|(view, _)| *view).collect();
        assert_eq!(held[0], 100);
        assert_eq!(held[held.len() - 3..], [full - 3, full - 1, full + 1]);
        assert_eq!(
            resolver.verdict(main[12], None),
            Verdict::Wait(Wait::MissingLink)
        );
    }

    /// C moves with every re-decide. A commit on another chain more than one
    /// walk below is placed all the same.
    #[test]
    fn a_deep_waiting_commit_is_placed_while_c_moves() {
        let store = Arc::new(Store::default());
        let top = 5 * WALK_BUDGET as usize;
        let main = build(&store, top as u64 + 20, 1);
        let fork = build(&store, 10, 2);
        let resolver = resolver(store, at(&main, top));
        resolver.offer_commit(&commit_qc(10, fork[10]));
        for (view, block) in (top as u64 + 1..).zip(&main[top + 1..top + 10]) {
            assert!(resolver.redecide_pending().is_empty());
            resolver.advance(*block, view);
        }
        assert!(resolver.diverged());
    }

    /// The gauge follows the list at once: a commit that finds no place at its
    /// admission counts, one only offered does not yet.
    #[test]
    fn the_gauge_counts_a_commit_that_waits_without_a_redecide() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let gauge = || {
            let metrics = snapshotter.snapshot().into_vec();
            metrics
                .into_iter()
                .find_map(|(key, _, _, value)| match value {
                    DebugValue::Gauge(value)
                        if key.key().name() == "n42_committed_head_pending_commits" =>
                    {
                        Some(value.into_inner())
                    }
                    _ => None,
                })
        };
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, at(&main, 10));
        let unknown = B256::repeat_byte(0x71);
        resolver.offer_commit(&commit_qc(31, unknown));
        assert_eq!(gauge(), Some(0.0));
        resolver.admit_commit(&commit_qc(30, unknown));
        assert_eq!(gauge(), Some(1.0));
        assert!(resolver.redecide_pending().is_empty());
        assert_eq!(gauge(), Some(2.0));
    }

    /// The highest waiting commit does not wait for a deep lower one.
    #[test]
    fn the_highest_waiting_commit_has_a_turn_of_its_own() {
        let store = Arc::new(Store::default());
        let top = 3 * WALK_BUDGET as usize;
        let main = build(&store, top as u64 + 5, 1);
        let resolver = resolver(store, at(&main, top));
        let high = commit_qc(top as u64 + 5, main[top + 5]);
        resolver.offer_commit(&commit_qc(10, main[10]));
        resolver.offer_commit(&high);
        assert_eq!(resolver.redecide_pending(), vec![high]);
    }

    /// A verified commit and the lock name two blocks in one view: the alarm, in
    /// either order, with no header of the commit's. One block is none.
    #[test]
    fn a_commit_in_the_locks_view_for_another_block_gives_the_alarm() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let lock = vote_domain_qc(15, main[15]);
        for (block, alarm) in [(B256::repeat_byte(0x71), true), (main[15], false)] {
            let commit = commit_qc(15, block);
            for (admitted, lock_first) in [(false, true), (false, false), (true, true)] {
                let resolver = resolver(store.clone(), at(&main, 10));
                if lock_first {
                    resolver.note_lock(&lock);
                }
                if admitted {
                    let conflict = resolver.admit_commit(&commit) == CommitAdmission::Conflict;
                    assert_eq!(conflict, alarm);
                } else {
                    resolver.offer_commit(&commit);
                }
                if !lock_first {
                    assert!(!resolver.diverged());
                    resolver.note_lock(&lock);
                }
                assert_eq!(resolver.diverged(), alarm, "lock first: {lock_first}");
                assert_eq!(resolver.verdict(main[16], None) == Verdict::Allow, !alarm);
            }
        }
    }

    /// The lock's chain gets votes past a waiting commit only from a lock above it:
    /// in the commit's own view the lock's block says nothing about it. With every
    /// link down to C here, a commit that is not on the way lets no vote past it.
    #[test]
    fn a_lock_in_a_waiting_commits_view_lets_no_vote_past_it() {
        for (view, link_missing, go) in [(15, true, false), (16, true, true), (16, false, false)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 20, 1);
            if link_missing {
                store.remove(&main[12]);
            }
            let resolver = resolver(store.clone(), at(&main, 10));
            resolver.offer_commit(&commit_qc(15, B256::repeat_byte(0x71)));
            // Put there past `note_lock`, which gives the alarm.
            *locked(&resolver.lock) = Some(vote_domain_qc(view, main[15]));
            assert_eq!(resolver.verdict(main[16], None) == Verdict::Allow, go);
        }
    }

    /// The walk from a voted block down to C is kept: the vote on the next block
    /// takes a few lookups, however far C is. One that is not through lets no vote
    /// go, and goes on.
    #[test]
    fn a_long_way_down_to_the_head_is_walked_once() {
        let store = Arc::new(Store::default());
        let top = 3 * WALK_BUDGET as usize;
        let main = build(&store, top as u64 + 20, 1);
        for (commit, go) in [(B256::repeat_byte(0x71), false), (main[1000], true)] {
            store.remove(&main[1000]);
            let looked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (count, headers) = (looked.clone(), store.clone());
            let links = HashBoundLinks::new(move |hash: &B256| {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                headers.0.lock().unwrap().get(hash).cloned()
            });
            let resolver = MarkerResolver::new(at(&main, 5), links);
            resolver.offer_commit(&commit_qc(1000, commit));
            resolver.note_lock(&vote_domain_qc(top as u64, main[top]));
            // Block 1000's header is what is missing when it is the commit.
            if !go {
                store.put(main[1000], encode(main[999], 1000, 1));
            }
            let mut turns = 0;
            while resolver.verdict(main[top], None) == Verdict::Wait(Wait::WalkTooLong) {
                turns += 1;
                assert!(turns < 10);
            }
            assert!(turns > 0, "more than one turn");
            for height in top..top + 20 {
                let before = looked.load(std::sync::atomic::Ordering::Relaxed);
                let verdict = resolver.verdict(main[height + 1], None);
                assert_eq!(verdict == Verdict::Allow, go, "{height}");
                let cost = looked.load(std::sync::atomic::Ordering::Relaxed) - before;
                assert!(cost < 40, "{cost} lookups at {height}");
            }
        }
    }

    /// A commit waiting for its link is dropped only when headers show it to be C
    /// or C's ancestor: C moves to a block far below it, and a fork right above
    /// that gets no vote. Its header known, and missing.
    #[test]
    fn a_waiting_commit_outlives_a_c_that_moves_below_it() {
        for header_known in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 200, 1);
            let fork = put_on(&store, main[3], 4, 9);
            let raw = store.remove(&main[100]).unwrap();
            let own = store.remove(&main[200]).unwrap();
            if header_known {
                store.put(main[200], own.to_vec());
            }
            let resolver = resolver(store.clone(), at(&main, 1));
            assert_eq!(
                resolver.admit_commit(&commit_qc(200, main[200])),
                CommitAdmission::Pending
            );
            // A certified block at height 3 becomes C, with whatever view.
            for (height, view) in [(2, 5), (3, 300)] {
                assert_eq!(
                    resolver.admit_commit(&commit_qc(view, main[height])),
                    CommitAdmission::Extends
                );
                resolver.advance(main[height], view);
                assert!(resolver.redecide_pending().is_empty());
                assert_eq!(resolver.pending(), vec![(200, main[200])], "{height}");
            }
            // At C's own view the vote is not held by a lower one, but the
            // commit is still looked for.
            let known = resolver.missing_link(B256::ZERO, None);
            assert_eq!(known, (!header_known).then_some((main[200], 200)));

            // The pull stops at 3 with no certificate of its own.
            let resolver = self::resolver(store.clone(), at(&main, 1));
            resolver.offer_commit(&commit_qc(200, main[200]));
            resolver.note_block(main[3]);
            assert!(resolver.redecide_pending().is_empty());
            for verdict in [
                resolver.verdict(fork, None),
                resolver.child_verdict(main[3]),
            ] {
                assert_eq!(verdict, Verdict::Wait(Wait::PendingCommit));
            }
            assert_eq!(resolver.pending(), vec![(200, main[200])]);
            store.put(main[100], raw.to_vec());
            store.put(main[200], own.to_vec());
            assert_eq!(resolver.redecide_pending().len(), 1);
        }
    }

    /// Two commits wait. When the higher one's chain is here it becomes C, and
    /// the lower one is looked for on it: there, both are forgotten; not there,
    /// votes wait for its header, and with it the alarm.
    #[test]
    fn a_lower_waiting_commit_is_looked_for_on_the_higher_ones_chain() {
        for (same_chain, header_known) in [(true, true), (false, true), (false, false)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 220, 1);
            let mut fork = main[..=150].to_vec();
            for height in 151..=200 {
                fork.push(put_on(&store, fork[height - 1], height as u64, 9));
            }
            let x = if same_chain { main[200] } else { fork[200] };
            let raw = store.remove(&main[100]).unwrap();
            let own = store.remove(&x).unwrap();
            if header_known {
                store.put(x, own.to_vec());
            }
            let resolver = resolver(store.clone(), at(&main, 1));
            let (low, high) = (commit_qc(200, x), commit_qc(210, main[210]));
            for commit in [&low, &high] {
                assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
            }
            // Held against the highest only.
            assert_eq!(resolver.verdict(main[211], None), Verdict::Allow);
            assert_eq!(
                resolver.verdict(main[90], None),
                Verdict::Wait(Wait::PendingCommit)
            );
            store.put(main[100], raw.to_vec());
            take_ready(&resolver);
            let go = resolver.verdict(main[211], None);
            if same_chain {
                assert_eq!(resolver.pending(), vec![]);
                assert_eq!(
                    resolver.marker(),
                    Marker::Committed {
                        hash: main[210],
                        view: 210
                    }
                );
                assert_eq!(go, Verdict::Allow);
                continue;
            }
            if !header_known {
                assert_eq!(go, Verdict::Wait(Wait::MissingLink));
                assert!(!resolver.diverged(), "no alarm without the header");
                assert_eq!(resolver.missing_link(B256::ZERO, None), Some((x, 200)));
                store.put(x, own.to_vec());
                take_ready(&resolver);
            }
            assert!(resolver.diverged());
        }
    }

    /// A waiting commit that is known to be on another chain holds the votes until
    /// it is decided: its own header is not enough. The missing one below it is
    /// asked for.
    #[test]
    fn a_commit_on_another_chain_holds_votes_until_it_is_decided() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        let mut fork = main[..=10].to_vec();
        for height in 11..=30 {
            fork.push(put_on(&store, fork[height - 1], height as u64, 9));
        }
        // More blocks than the committed chain has at a higher view.
        let own = store.remove(&fork[30]).unwrap();
        let parent = store.remove(&fork[29]).unwrap();
        let mut resolver = resolver(store.clone(), at(&main, 5));
        let (low, high) = (commit_qc(24, fork[30]), commit_qc(25, main[25]));
        assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
        assert_eq!(resolver.admit_commit(&high), CommitAdmission::Extends);
        resolver.advance(main[25], 25);
        take_ready(&resolver);
        let held = Verdict::Wait(Wait::MissingLink);
        assert_eq!(resolver.verdict(main[26], None), held);

        // Its header alone decides nothing: C is lower and the parent is missing.
        store.put(fork[30], own.to_vec());
        assert_eq!(resolver.verdict(main[26], None), held, "not decided yet");
        take_ready(&resolver);
        assert_eq!(resolver.verdict(main[26], None), held, "no link to C");
        assert!(!resolver.diverged());
        let asked: Vec<_> = (0..2)
            .map(|_| resolver.missing_link(B256::ZERO, None))
            .collect();
        assert!(asked.contains(&Some((fork[29], 0))), "{asked:?}");

        // The parent is here, and the next decision is not due: still held.
        resolver.redecide_every = std::time::Duration::from_secs(3600);
        *locked(&resolver.redecided_at) = Some(std::time::Instant::now());
        store.put(fork[29], parent.to_vec());
        take_ready(&resolver);
        assert!(!resolver.diverged());
        assert_eq!(resolver.verdict(main[26], None), held, "not due yet");
        *locked(&resolver.redecided_at) = None;
        take_ready(&resolver);
        assert!(resolver.diverged());
    }

    /// The same with the interval between two decisions of a running node: no
    /// vote goes out from the header's arrival to the alarm.
    #[test]
    fn no_vote_goes_out_between_the_header_and_the_alarm() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        let mut fork = main[..=10].to_vec();
        for height in 11..=20 {
            fork.push(put_on(&store, fork[height - 1], height as u64, 9));
        }
        let own = store.remove(&fork[20]).unwrap();
        let mut resolver = resolver(store.clone(), at(&main, 5));
        let (low, high) = (commit_qc(24, fork[20]), commit_qc(25, main[25]));
        assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
        assert_eq!(resolver.admit_commit(&high), CommitAdmission::Extends);
        resolver.advance(main[25], 25);
        take_ready(&resolver);
        resolver.redecide_every = REDECIDE_EVERY;
        *locked(&resolver.redecided_at) = Some(std::time::Instant::now());
        store.put(fork[20], own.to_vec());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !resolver.diverged() {
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
            assert!(std::time::Instant::now() < end, "never decided");
            std::thread::sleep(std::time::Duration::from_millis(5));
            take_ready(&resolver);
        }
        assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
    }

    /// The headers show a held commit to be on C's chain after all: the hold ends
    /// with that decision.
    #[test]
    fn a_hold_ends_when_the_commit_is_shown_to_be_on_the_chain() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        let own = store.remove(&main[15]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 20));
        // Views that no honest chain has: the block stands below the C it was
        // first held against.
        let low = commit_qc(24, main[15]);
        assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
        resolver.advance(main[25], 25);
        take_ready(&resolver);
        let held = Verdict::Wait(Wait::MissingLink);
        assert_eq!(resolver.verdict(main[26], None), held);
        store.put(main[15], own.to_vec());
        assert_eq!(resolver.verdict(main[26], None), held, "not decided yet");
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![]);
        assert!(!resolver.diverged());
        assert_eq!(resolver.verdict(main[26], None), Verdict::Allow);
    }

    /// Decided to stand on C's chain above C with a lower view: kept, and the hold
    /// ends.
    #[test]
    fn a_hold_ends_when_the_commit_is_shown_to_be_above_c() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        let own = store.remove(&main[30]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 5));
        let low = commit_qc(24, main[30]);
        assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
        resolver.advance(main[25], 25);
        take_ready(&resolver);
        assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
        store.put(main[30], own.to_vec());
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![(24, main[30])]);
        assert_eq!(resolver.verdict(main[26], None), Verdict::Allow);
    }

    /// The anchor at a height where C's chain has another block: its header is
    /// here, and the walk down to it takes several turns. Votes wait until it is
    /// through.
    #[test]
    fn an_anchor_holds_votes_until_the_walk_to_it_is_through() {
        let store = Arc::new(Store::default());
        let main = build(&store, 5 * WALK_BUDGET, 1);
        let fork = build(&store, 12, 2);
        let top = main.len() - 2;
        for anchor in [main[12], fork[12]] {
            let raw = store.remove(&anchor).unwrap();
            let resolver = MarkerResolver::new(at(&main, top), seed_chain(store.clone()))
                .with_anchor_height(Some(13))
                .with_seed_sources(vec![(SeedSource::Cp1Anchor, commit_qc(12, anchor))]);
            let held = Verdict::Wait(Wait::MissingLink);
            for _ in 0..20 {
                resolver.redecide_pending();
            }
            assert_eq!(resolver.verdict(main[top + 1], None), held);
            store.put(anchor, raw.to_vec());
            let mut turns = 0;
            while !locked(&resolver.below).is_empty() {
                assert_eq!(resolver.verdict(main[top + 1], None), held, "turn {turns}");
                resolver.redecide_pending();
                turns += 1;
                assert!(turns < 20);
            }
            assert!(turns > 1, "the walk took more than one turn");
            assert_eq!(resolver.diverged(), anchor == fork[12]);
            let after = resolver.verdict(main[top + 1], None);
            assert_eq!(after == Verdict::Allow, anchor == main[12]);
        }
    }

    /// What the engine does with the ready ones.
    fn take_ready<L: ChainView + EmbeddedQcs + Send + Sync>(resolver: &MarkerResolver<L>) {
        for _ in 0..2 {
            for commit in resolver.redecide_pending() {
                if resolver.admit_commit(&commit) == CommitAdmission::Extends {
                    resolver.advance(commit.block_hash, commit.view);
                }
            }
        }
    }

    fn put_on(store: &Store, parent: B256, number: u64, salt: u64) -> B256 {
        let raw = encode(parent, number, salt);
        let hash = keccak256(&raw);
        store.put(hash, raw);
        hash
    }

    /// Two verified commits of one view name two blocks: the alarm, whether the
    /// first one waits or is C, with no header needed.
    #[test]
    fn two_commits_of_one_view_give_the_alarm() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let (one, other) = (B256::repeat_byte(0x71), B256::repeat_byte(0x72));
        let waiting = resolver(store.clone(), at(&main, 10));
        assert_eq!(
            waiting.admit_commit(&commit_qc(30, one)),
            CommitAdmission::Pending
        );
        assert_eq!(
            waiting.admit_commit(&commit_qc(30, one)),
            CommitAdmission::Pending
        );
        assert_eq!(
            waiting.admit_commit(&commit_qc(30, other)),
            CommitAdmission::Conflict
        );
        assert!(waiting.diverged());
        let known = resolver(store, at(&main, 10));
        known.offer_commit(&commit_qc(10, other));
        assert!(known.diverged());
    }

    /// A commit below C that comes late is placed by headers without holding a
    /// vote; on another chain it is the alarm. A second copy costs no walk.
    #[test]
    fn a_late_lower_commit_is_placed_without_holding_votes() {
        let store = Arc::new(Store::default());
        let main = build(&store, 900, 1);
        let fork = build(&store, 20, 2);
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (count, headers) = (Arc::clone(&reads), store.clone());
        let links = HashBoundLinks::new(move |hash: &B256| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            headers.0.lock().unwrap().get(hash).cloned()
        });
        let resolver = MarkerResolver::new(at(&main, 800), links);
        let own = store.remove(&fork[20]).unwrap();
        for late in [commit_qc(20, fork[20]), commit_qc(5, main[5])] {
            resolver.offer_commit(&late);
            assert_eq!(resolver.verdict(main[801], None), Verdict::Allow);
        }
        take_ready(&resolver);
        assert_eq!(
            resolver.pending(),
            vec![(20, fork[20])],
            "the other is placed"
        );
        assert_eq!(resolver.verdict(main[801], None), Verdict::Allow);
        reads.store(0, std::sync::atomic::Ordering::Relaxed);
        resolver.offer_commit(&commit_qc(5, main[5]));
        resolver.offer_commit(&commit_qc(800, main[800]));
        take_ready(&resolver);
        assert!(reads.load(std::sync::atomic::Ordering::Relaxed) < 10);
        store.put(fork[20], own.to_vec());
        resolver.offer_commit(&commit_qc(5, main[5]));
        take_ready(&resolver);
        assert!(resolver.diverged());
    }

    /// A commit on C's chain above C with a lower view than C's is no ancestor of
    /// C: it is kept, and forgotten once C has moved past it.
    #[test]
    fn a_commit_above_c_with_a_lower_view_is_kept() {
        let store = Arc::new(Store::default());
        let main = build(&store, 50, 1);
        let resolver = resolver(store, at(&main, 45));
        let c_view = resolver.committed_view().unwrap();
        resolver.offer_commit(&commit_qc(c_view - 1, main[46]));
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![(c_view - 1, main[46])]);
        resolver.advance(main[47], c_view + 2);
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![]);
        assert!(!resolver.diverged());
    }

    /// No commit is known and one comes by any road, below the lock: it is C once
    /// headers show the lock's block to stand on it, over any distance; another
    /// chain is the alarm; until then it waits and the gap is named.
    #[test]
    fn a_first_commit_below_the_lock_is_placed_by_the_lock() {
        let store = Arc::new(Store::default());
        let top = 2 * MAX_WALK as usize + 300;
        let main = build(&store, top as u64, 1);
        let fork = build(&store, 20, 2);
        let x = commit_qc(20, main[20]);
        let lock = |view, block| vote_domain_qc(view, block);
        let wait = Verdict::Wait(Wait::MarkerUnavailable);
        for (offered, held, outcome) in [
            // (a): above the lock's view, or the lock's own block and view.
            (&x, lock(12, main[12]), Some(true)),
            (&x, lock(20, main[20]), Some(true)),
            // (b): the lock's block stands on it.
            (&x, lock(top as u64, main[top]), Some(true)),
            // Neither: another chain, another block in the same view.
            (
                &commit_qc(20, fork[20]),
                lock(top as u64, main[top]),
                Some(false),
            ),
            (&commit_qc(20, fork[20]), lock(20, main[20]), Some(false)),
        ] {
            let resolver = resolver(store.clone(), Marker::Unavailable);
            resolver.note_lock(&held);
            assert!(resolver.wants_commit());
            resolver.offer_commit(offered);
            for _ in 0..3 {
                take_ready(&resolver);
            }
            assert_eq!(resolver.committed_view(), outcome.unwrap().then_some(20));
            assert_eq!(resolver.diverged(), !outcome.unwrap());
        }
        // Headers missing: asked for, no vote.
        let resolver = resolver(store.clone(), Marker::Unavailable);
        resolver.note_lock(&lock(top as u64, main[top]));
        let gap = store.remove(&main[500]).unwrap();
        let own = store.remove(&main[20]).unwrap();
        resolver.offer_commit(&x);
        for (missing, raw) in [((main[20], 20), own), ((main[500], 0), gap)] {
            for _ in 0..3 {
                take_ready(&resolver);
            }
            assert_eq!(resolver.verdict(main[top], None), wait);
            for _ in 0..3 {
                resolver.missing_link(B256::ZERO, None);
            }
            assert_eq!(resolver.missing_link(B256::ZERO, None), Some(missing));
            store.put(missing.0, raw.to_vec());
        }
        for _ in 0..3 {
            take_ready(&resolver);
        }
        assert_eq!(resolver.committed_view(), Some(20));
        assert_eq!(resolver.known_commit().unwrap().view, 20);
        // Its lock lies more than one walk above C; the way is kept.
        for _ in 0..3 {
            let _ = resolver.verdict(main[top], None);
        }
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
    }

    /// C and the lock on two chains, or in one view: the alarm.
    #[test]
    fn a_lock_on_another_chain_than_c_gives_the_alarm() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 2);
        for (lock, alarm) in [
            (vote_domain_qc(25, main[25]), false),
            (vote_domain_qc(12, fork[12]), false),
            (vote_domain_qc(25, fork[25]), true),
            (vote_domain_qc(20, fork[20]), true),
        ] {
            let resolver = resolver(store.clone(), at(&main, 20));
            resolver.note_lock(&lock);
            let _ = resolver.verdict(main[26], None);
            assert_eq!(resolver.diverged(), alarm, "{}", lock.view);
        }
    }

    /// Marker, snapshot and stored head lie more than one walk apart from each
    /// other: the start goes on, and a commit in a header deeper than the
    /// first look is found.
    #[test]
    fn long_ways_between_marker_snapshot_and_head_end() {
        for distance in [1282usize, 5000] {
            let store = Arc::new(Store::default());
            let top = 2 * distance + 20;
            let main = build(&store, top as u64 + 1, 1);
            let inputs = |snapshot| SeedInputs {
                marker: Some(Ok(commit_qc(20, main[20]))),
                snapshot_commit: snapshot,
                head: Some(main[top]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let mut chain = seed_chain(store.clone());
            let middle = distance + 20;
            chain
                .embedded
                .insert(main[middle + 1], h2_commit_qc(middle as u64, main[middle]));
            for snapshot in [Some(commit_qc(middle as u64, main[middle])), None] {
                let inputs = inputs(snapshot);
                let got = seed(&inputs, &chain);
                let links = SeedChain {
                    links: seed_chain(store.clone()).links,
                    embedded: chain.embedded.clone(),
                };
                let resolver = MarkerResolver::new(got.marker, links)
                    .with_reseed(identity(), set())
                    .with_start(got.commit, inputs.head)
                    .with_seed_sources(got.others);
                resolver.note_lock(&vote_domain_qc(top as u64, main[top]));
                let mut calls = 0;
                while resolver.marker() != at(&main, middle)
                    || resolver.verdict(main[top + 1], None) != Verdict::Allow
                {
                    take_ready(&resolver);
                    calls += 1;
                    assert!(calls < 20, "{:?}", resolver.marker());
                }
            }
        }
    }

    /// Many commits wait above a long stretch, and a header below them is missing:
    /// the walk down the stretch ends, and the vote goes.
    #[test]
    fn many_waiting_commits_above_a_long_stretch_hold_the_vote_for_some_turns_only() {
        let store = Arc::new(Store::default());
        let top = 2 * WALK_BUDGET as usize + 60;
        let main = build(&store, top as u64 + 1, 1);
        store.remove(&main[30]).unwrap();
        let resolver = resolver(store, at(&main, 10));
        for height in [40].into_iter().chain(top - 2 * WALKS_KEPT..=top) {
            resolver.hold_pending(&commit_qc(height as u64, main[height]), None, None);
        }
        let next = main[top + 1];
        let turns = (0..20).find(|_| resolver.verdict(next, None) == Verdict::Allow);
        assert!(turns.is_some(), "{:?}", resolver.verdict(next, None));
    }

    /// The CommitQC in a new block's header is offered with that block, also between
    /// two looks at the headers and when the block it names is not here.
    #[test]
    fn a_commit_in_a_new_blocks_header_is_offered_at_once() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let named = B256::repeat_byte(0x71);
        let mut chain = seed_chain(store);
        chain.embedded.insert(main[25], h2_commit_qc(22, named));
        chain.embedded.insert(main[26], h2_commit_qc(21, main[21]));
        let mut resolver = MarkerResolver::new(at(&main, 20), chain).with_reseed(identity(), set());
        resolver.look_every = std::time::Duration::from_secs(3600);
        *locked(&resolver.looked_at) = Some(std::time::Instant::now());
        resolver.note_block(main[25]);
        assert_eq!(resolver.pending(), vec![(22, named)]);
        resolver.note_block(main[26]);
        assert_eq!(resolver.pending(), vec![(22, named)], "below the known one");
    }

    /// Below the known commit's view a header's CommitQC still counts when it names
    /// a second block in the view of C, of a waiting commit, of the lock or of the
    /// known one.
    #[test]
    fn a_second_block_in_a_view_is_found_in_a_new_blocks_header() {
        for (view, expected) in [(20, true), (22, true), (23, true), (24, true), (21, false)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let named = B256::repeat_byte(0x71);
            let mut chain = seed_chain(store);
            chain.embedded.insert(main[25], h2_commit_qc(view, named));
            let mut resolver =
                MarkerResolver::new(at(&main, 20), chain).with_reseed(identity(), set());
            resolver.look_every = std::time::Duration::from_secs(3600);
            *locked(&resolver.looked_at) = Some(std::time::Instant::now());
            for (view, block) in [(22, 0x22), (24, 0x24)] {
                resolver.offer_commit(&commit_qc(view, B256::repeat_byte(block)));
            }
            resolver.note_lock(&vote_domain_qc(23, main[23]));
            assert!(!resolver.diverged());
            resolver.note_block(main[25]);
            assert_eq!(resolver.diverged(), expected, "view {view}");
        }
    }

    /// Two commits wait and the block stands on the higher one: with every header
    /// down to C here, a lower one that is not on that way holds the vote, before
    /// the next decision is due and after C moved. On the way, or with a header
    /// missing, it holds nothing.
    #[test]
    fn a_lower_waiting_commit_that_is_passed_by_holds_the_vote() {
        for (own_chain, top) in [(false, 30), (true, 30), (false, 3 * WALK_BUDGET as usize)] {
            let store = Arc::new(Store::default());
            let main = build(&store, top as u64 + 1, 1);
            let gap = store.remove(&main[25]).unwrap();
            let mut resolver = resolver(store.clone(), at(&main, 10));
            let low = match own_chain {
                true => main[22],
                false => B256::repeat_byte(0x55),
            };
            let high = commit_qc(top as u64, main[top]);
            assert_eq!(
                resolver.admit_commit(&commit_qc(22, low)) == CommitAdmission::Extends,
                own_chain
            );
            resolver.hold_pending(&commit_qc(22, low), None, None);
            let _ = resolver.admit_commit(&high);
            resolver.hold_pending(&high, None, None);
            resolver.redecide_every = std::time::Duration::from_secs(3600);
            *locked(&resolver.redecided_at) = Some(std::time::Instant::now());
            let next = main[top + 1];
            let mut verdict = resolver.verdict(next, None);
            for _ in 0..8 {
                verdict = resolver.verdict(next, None);
            }
            assert_eq!(verdict, Verdict::Allow, "a header is missing");

            store.put(main[25], gap.to_vec());
            let mut verdicts = Vec::new();
            for _ in 0..8 {
                verdicts.push(resolver.verdict(next, None));
            }
            assert_eq!(verdicts[7] == Verdict::Allow, own_chain, "{verdicts:?}");
            assert_eq!(verdicts.contains(&Verdict::Allow), own_chain);
            assert_eq!(
                resolver.child_verdict(main[top]) == Verdict::Allow,
                own_chain
            );
            assert!(!resolver.diverged(), "its header decides");

            // C moves to the higher one: the hold stays.
            resolver.advance(main[top], top as u64);
            for _ in 0..8 {
                assert_eq!(resolver.verdict(next, None) == Verdict::Allow, own_chain);
                take_ready(&resolver);
            }
        }
    }

    /// Under Genesis a failed read of the store head is a wait and the marker
    /// stays; an empty store allows.
    #[test]
    fn an_unreadable_store_head_waits_and_keeps_genesis() {
        let store = Arc::new(Store::default());
        let main = build(&store, 3, 1);
        let empty = resolver(store.clone(), genesis())
            .with_store_head(Box::new(|| Some((0, identity().genesis_hash))));
        assert_eq!(empty.verdict(main[1], None), Verdict::Allow);
        assert_eq!(empty.marker(), genesis());
        let read = Arc::new(Mutex::new(None));
        let now = Arc::clone(&read);
        let unreadable =
            resolver(store, genesis()).with_store_head(Box::new(move || *now.lock().unwrap()));
        let unknown = Verdict::Wait(Wait::HeadUnknown);
        assert_eq!(unreadable.verdict(main[1], None), unknown);
        assert_eq!(unreadable.child_verdict(main[1]), unknown);
        assert_eq!(unreadable.marker(), genesis());
        *read.lock().unwrap() = Some((1, main[1]));
        assert_eq!(unreadable.verdict(main[2], None), Verdict::Allow);
    }

    type SharedHead = Arc<Mutex<(u64, B256)>>;

    fn with_head(
        chain: SeedChain,
    ) -> (
        SharedHead,
        MarkerResolver<impl ChainView + EmbeddedQcs + Send + Sync>,
    ) {
        let head: SharedHead = Arc::new(Mutex::new((0, identity().genesis_hash)));
        let read = Arc::clone(&head);
        let resolver = MarkerResolver::new(genesis(), chain)
            .with_reseed(identity(), set())
            .with_store_head(Box::new(move || Some(*read.lock().unwrap())));
        (head, resolver)
    }

    /// The execution layer's head also moves to uncommitted blocks (every
    /// import, and a leader's build on its lock). While they lead down to
    /// genesis and carry no CommitQC, genesis stays the committed head.
    #[test]
    fn a_store_head_on_uncommitted_blocks_keeps_genesis() {
        let store = Arc::new(Store::default());
        let top = 2 * MAX_WALK as usize + 100;
        let main = build(&store, top as u64, 1);
        let (head, resolver) = with_head(seed_chain(store.clone()));
        for height in 1..=3usize {
            *head.lock().unwrap() = (height as u64, main[height]);
            assert_eq!(resolver.verdict(main[height + 1], None), Verdict::Allow);
            assert_eq!(resolver.child_verdict(main[height]), Verdict::Allow);
        }
        // A long one is looked through over several calls.
        *head.lock().unwrap() = (top as u64, main[top]);
        let long = Verdict::Wait(Wait::WalkTooLong);
        assert_eq!(resolver.verdict(main[4], None), long);
        assert_eq!(resolver.verdict(main[4], None), long);
        assert_eq!(resolver.verdict(main[4], None), Verdict::Allow);
        assert_eq!(resolver.marker(), genesis());

        let (head, resolver) = with_head(seed_chain(store.clone()));
        *head.lock().unwrap() = (9, main[9]);
        let raw = store.remove(&main[6]).unwrap();
        assert_eq!(
            resolver.verdict(main[4], None),
            Verdict::Wait(Wait::MissingLink),
            "nothing is known about the store's chain"
        );
        store.put(main[6], raw.to_vec());
        assert_eq!(resolver.verdict(main[4], None), Verdict::Allow);
    }

    /// A store head above a CommitQC, or on another genesis, is no fresh chain:
    /// the commit is C when it verifies, else votes wait for one that does.
    #[test]
    fn a_store_head_that_names_a_commit_closes_genesis() {
        let store = Arc::new(Store::default());
        let top = MAX_WALK as usize + 100;
        let main = build(&store, top as u64, 1);
        let sibling = build(&store, 1, 2);
        let mut chain = seed_chain(store.clone());
        chain.embedded.insert(main[2], h2_commit_qc(1, main[1]));
        let (head, resolver) = with_head(chain);
        *head.lock().unwrap() = (top as u64, main[top]);
        assert_eq!(
            resolver.verdict(sibling[1], None),
            Verdict::Wait(Wait::WalkTooLong)
        );
        assert_eq!(
            resolver.verdict(sibling[1], None),
            Verdict::Refuse(Refuse::NotAncestorOfHead)
        );
        assert_eq!(resolver.marker(), at(&main, 1));

        let mut chain = seed_chain(store.clone());
        let mut forged = h2_commit_qc(1, main[1]);
        forged.view = 7;
        chain.embedded.insert(main[2], forged);
        let foreign = build_on(B256::repeat_byte(0x44), &store, 3, 1);
        for (chain, stored) in [(chain, main[3]), (seed_chain(store.clone()), foreign[3])] {
            let (head, resolver) = with_head(chain);
            *head.lock().unwrap() = (3, stored);
            assert_eq!(
                resolver.verdict(sibling[1], None),
                Verdict::Wait(Wait::MarkerUnavailable)
            );
            assert_eq!(resolver.marker(), Marker::Unavailable);
        }
    }

    /// Ruling 60: before the first commit a chain of any length down to
    /// genesis is decided, [`WALK_BUDGET`] headers a call; another genesis at
    /// its end is refused, and a missing header waits and is named.
    #[test]
    fn a_long_uncommitted_chain_is_decided_over_several_calls() {
        let store = Arc::new(Store::default());
        let top = 2 * MAX_WALK as usize + 100;
        let main = build(&store, top as u64, 1);
        let foreign = build_on(B256::repeat_byte(0x44), &store, top as u64, 1);
        let resolver = resolver(store.clone(), genesis());
        let long = Verdict::Wait(Wait::WalkTooLong);
        assert_eq!(resolver.verdict(main[top - 1], None), long);
        assert_eq!(resolver.verdict(main[top - 1], None), long);
        assert_eq!(resolver.verdict(main[top - 1], None), Verdict::Allow);
        // The next block, and a build on it, stand on a decided chain.
        assert_eq!(
            resolver.verdict(B256::repeat_byte(0x99), Some(main[top - 1])),
            Verdict::Allow
        );
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
        assert_eq!(resolver.child_verdict(main[top]), Verdict::Allow);

        assert_eq!(resolver.verdict(foreign[top], None), long);
        assert_eq!(resolver.verdict(foreign[top], None), long);
        assert_eq!(
            resolver.verdict(foreign[top], None),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );

        let gap = store.remove(&main[50]).unwrap();
        let resolver = self::resolver(store.clone(), genesis());
        for _ in 0..2 {
            assert_eq!(resolver.verdict(main[top], None), long);
        }
        let missing = Verdict::Wait(Wait::MissingLink);
        assert_eq!(resolver.verdict(main[top], None), missing);
        assert_eq!(resolver.missing_link(main[top], None), Some((main[50], 0)));
        store.put(main[50], gap.to_vec());
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
        assert_eq!(resolver.missing_link(main[top], None), None);
    }

    /// What to fetch: the first unknown block above C, genesis included.
    #[test]
    fn the_missing_link_is_named_down_to_c() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let first = resolver(store.clone(), genesis());
        let later = resolver(store.clone(), at(&main, 10));
        for resolver in [&first, &later] {
            assert_eq!(resolver.missing_link(main[20], None), None);
        }
        let new = B256::repeat_byte(0x99);
        store.remove(&main[15]);
        let gap = Some((main[15], 0));
        let missing = Verdict::Wait(Wait::MissingLink);
        let first = resolver(store.clone(), genesis());
        assert_eq!(first.verdict(main[20], None), missing);
        assert_eq!(first.missing_link(main[20], None), gap);
        assert_eq!(later.missing_link(new, Some(main[16])), gap);
        assert_eq!(first.missing_link(new, None), Some((new, 0)));
        assert_eq!(first.missing_link(B256::ZERO, None), None);
        store.remove(&main[5]);
        assert_eq!(first.missing_link(main[14], None), Some((main[5], 0)));
        assert_eq!(later.missing_link(main[14], None), None, "below C");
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
        let hash = identity().genesis_hash;
        assert_eq!(load_marker(&path, &set, profile, false, hash), genesis());
        assert_eq!(
            load_marker(&path, &set, profile, true, hash),
            Marker::Unavailable
        );
        std::fs::write(
            crate::persistence::committed_head_path(&path),
            crate::persistence::encode_committed_head(&commit_qc(9, block)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, true, hash),
            Marker::Committed {
                hash: block,
                view: 9
            }
        );
        std::fs::write(crate::persistence::committed_head_path(&path), b"N42C junk").unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, false, hash),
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
    /// in for C; with no other source on a chain from genesis C is genesis,
    /// else the next.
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
        assert_eq!(got.marker, genesis());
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

    /// The highest candidate that verifies wins, also beside a marker that does
    /// not verify or read.
    #[test]
    fn the_highest_verified_candidate_wins() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let chain = seed_chain(store);
        let mut forged = commit_qc(29, main[29]);
        forged.block_hash = main[28];
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(18, main[18]))),
            snapshot_commit: Some(commit_qc(20, main[20])),
            lock: Some(commit_qc(24, main[24])),
            head: Some(main[30]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 24));
        assert_eq!(got.source, Some(SeedSource::CommitDomainLock));
        assert_eq!(got.skipped, vec![]);
        for damaged in [Ok(forged), Err("checksum mismatch".into())] {
            let inputs = SeedInputs {
                marker: Some(damaged),
                ..inputs.clone()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(got.marker, at(&main, 24));
            assert_eq!(got.skipped.len(), 1);
            assert_eq!(got.others.len(), 1);
        }
    }

    /// 12-17 ruling, condition 1, the rehearsal-B shape: a member upgraded
    /// from the pin has no marker; its Round-1 lock is skipped and the
    /// highest verified source (the snapshot's last CommitQC) seeds C. The
    /// lower CP1 anchor, on C's chain, is checked and accepted; nothing is
    /// pending and votes on C's chain are allowed.
    #[test]
    fn with_no_marker_the_highest_verified_source_seeds_c_and_votes_go() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let mut round1_lock = commit_qc(28, main[28]);
        round1_lock.block_hash = main[27];
        let inputs = SeedInputs {
            marker: None,
            snapshot_commit: Some(commit_qc(28, main[28])),
            lock: Some(round1_lock),
            cp1_anchor: Some(commit_qc(12, main[12]).into()),
            head: Some(main[28]),
            chain_has_blocks: true,
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!(got.marker, at(&main, 28));
        assert_eq!(got.source, Some(SeedSource::SnapshotCommit));
        assert_eq!(got.skipped.len(), 1, "the Round-1 lock");
        assert_eq!(got.skipped[0].0, SeedSource::CommitDomainLock);
        let resolver =
            MarkerResolver::new(got.marker, seed_chain(store)).with_seed_sources(got.others);
        assert_eq!(resolver.pending_commits(), 0);
        assert_eq!(resolver.verdict(main[29], None), Verdict::Allow);
    }

    /// 12-17 ruling, condition 1: with no marker, two verified sources with
    /// a decidable conflict (the CP1 anchor on another chain than the
    /// snapshot's commit) record the divergence at start.
    #[test]
    fn with_no_marker_two_verified_sources_in_conflict_record_the_divergence() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 2);
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        let inputs = SeedInputs {
            snapshot_commit: Some(commit_qc(28, main[28])),
            cp1_anchor: Some(commit_qc(12, fork[12]).into()),
            head: Some(main[28]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!(got.marker, at(&main, 28));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store))
            .with_divergence_flag(flag.clone())
            .with_seed_sources(got.others);
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        assert!(flag.exists());
    }

    /// Ruling 60: a marker thousands of blocks below a verified commit holds no
    /// vote: C is the highest
    /// source at once, from the snapshot or from a stored header. The marker is
    /// checked in the background, [`WALK_BUDGET`] headers a turn, and the end
    /// of the check is known.
    #[test]
    fn a_stale_marker_far_below_the_highest_commit_holds_no_vote() {
        let store = Arc::new(Store::default());
        let top = 3000;
        let main = build(&store, top as u64 + 2, 1);
        let mut embedded = seed_chain(store.clone());
        embedded
            .embedded
            .insert(main[top + 1], h2_commit_qc(top as u64, main[top]));
        for (snapshot_commit, chain) in [
            (
                Some(commit_qc(top as u64, main[top])),
                seed_chain(store.clone()),
            ),
            (None, embedded),
        ] {
            let inputs = SeedInputs {
                marker: Some(Ok(commit_qc(20, main[20]))),
                snapshot_commit,
                head: Some(main[top + 1]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(got.marker, at(&main, top));
            let resolver = MarkerResolver::new(got.marker, chain).with_seed_sources(got.others);
            let allowed = || {
                assert_eq!(resolver.pending_commits(), 0);
                assert_eq!(resolver.verdict(main[top + 2], None), Verdict::Allow);
            };
            allowed();
            assert_eq!(resolver.check_below(false), vec![], "2048 of 2980 headers");
            allowed();
            assert_eq!(
                resolver.check_below(false),
                vec![(SeedSource::Marker, top as u64 - 20, Verdict::Allow)]
            );
            allowed();
            assert!(locked(&resolver.below).is_empty(), "done once");
        }
    }

    /// The same marker on another chain: the turn that finds it records the
    /// divergence and stops every vote and proposal.
    #[test]
    fn a_stale_marker_on_another_chain_gives_the_alarm_and_stops() {
        let store = Arc::new(Store::default());
        let top = 3000;
        let main = build(&store, top as u64 + 1, 1);
        let fork = build(&store, 20, 2);
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(20, fork[20]))),
            snapshot_commit: Some(commit_qc(top as u64, main[top])),
            head: Some(main[top]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store))
            .with_divergence_flag(flag.clone())
            .with_seed_sources(got.others);
        // The engine's vote path runs the re-decide.
        assert!(resolver.redecide_pending().is_empty());
        assert!(!flag.exists(), "2048 of 2980 headers");
        assert!(resolver.redecide_pending().is_empty());
        assert!(flag.exists());
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        let stopped = Verdict::Refuse(Refuse::Diverged);
        assert_eq!(resolver.verdict(main[top + 1], None), stopped);
        assert_eq!(resolver.child_verdict(main[top]), stopped);
    }

    /// The highest source's block is not here yet: votes wait and it is the
    /// block to fetch. Once here, a marker on another chain is the divergence.
    #[test]
    fn a_highest_source_without_its_links_waits_and_is_decided_when_they_come() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 3);
        let raws = [22usize, 26].map(|n| (fork[n], store.remove(&fork[n]).unwrap()));
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(20, main[20]))),
            snapshot_commit: Some(commit_qc(26, fork[26])),
            head: Some(main[25]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_seed_sources(got.others);
        assert_eq!(resolver.marker(), at(&fork, 26));
        assert_eq!(
            resolver.verdict(main[21], None),
            Verdict::Wait(Wait::HeadUnknown)
        );
        assert_eq!(
            resolver.missing_link(B256::ZERO, None),
            Some((fork[26], 26))
        );
        for (hash, raw) in raws {
            store.put(hash, raw.to_vec());
        }
        assert!(resolver.redecide_pending().is_empty());
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
    }

    /// The highest CommitQC in a header of the head's or of the lock's block that
    /// verifies counts, wherever its block lies; C is the certified block, not the
    /// header carrying it.
    #[test]
    fn an_embedded_qc_seeds_the_block_it_certifies() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let fork = build(&store, 20, 2);
        let mut chain = seed_chain(store.clone());
        chain.embedded.insert(main[16], h2_commit_qc(15, main[15]));
        chain.embedded.insert(fork[20], h2_commit_qc(19, fork[19]));
        let inputs = SeedInputs {
            head: Some(main[20]),
            chain_has_blocks: true,
            ..Default::default()
        };
        assert_eq!(seed(&inputs, &chain).marker, at(&main, 15));
        // A QC whose signature fails is skipped and the next one is used.
        let mut bad = h2_commit_qc(17, main[17]);
        bad.aggregate_signature = h2_commit_qc(17, main[16]).aggregate_signature;
        chain.embedded.insert(main[18], bad);
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 15));
        assert_eq!(got.skipped[0].0, SeedSource::EmbeddedHeaderQc);
        // The lock's block is a way to look down from too.
        let lock = SeedInputs {
            lock: Some(vote_domain_qc(20, fork[20])),
            ..inputs.clone()
        };
        let got = seed(&lock, &chain);
        assert_eq!(got.marker, at(&fork, 19));
        assert_eq!(got.commit.map(|qc| qc.block_hash), Some(fork[19]));
        // One for a block on another chain counts, and the other is checked
        // against it.
        chain.embedded.insert(main[19], h2_commit_qc(18, fork[18]));
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&fork, 18));
        let resolver =
            MarkerResolver::new(got.marker, seed_chain(store)).with_seed_sources(got.others);
        assert!(resolver.diverged());
    }

    /// Second review, findings 1 and 5: after start, a newly known block
    /// re-seeds a Genesis or Unavailable resolver from the verified CommitQCs
    /// on the walk down from it; without one Genesis stays (ruling 60).
    #[test]
    fn a_new_block_reseeds_or_keeps_genesis() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let mut chain = seed_chain(Arc::clone(&store));
        let resolver = MarkerResolver::new(genesis(), seed_chain(Arc::clone(&store)))
            .with_reseed(identity(), set());
        for height in [1, 20] {
            resolver.note_block(main[height]);
            assert_eq!(resolver.marker(), genesis(), "height {height}");
        }
        // A header carrying a verified CommitQC for main[15] arrives.
        chain.embedded.insert(main[16], h2_commit_qc(15, main[15]));
        let resolver =
            MarkerResolver::new(Marker::Unavailable, chain).with_reseed(identity(), set());
        resolver.note_block(main[20]);
        take_ready(&resolver);
        assert_eq!(resolver.marker(), at(&main, 15));
        // Committed: a note changes nothing.
        resolver.note_block(main[3]);
        assert_eq!(resolver.marker(), at(&main, 15));
    }

    /// Coordinator condition (4) and genesis (ruling 60, start rule): with no
    /// source, a stored chain is a fresh one only when it leads down to genesis
    /// and none of its headers carries a CommitQC.
    #[test]
    fn a_stored_chain_is_fresh_only_down_to_genesis_without_a_commit() {
        let store = Arc::new(Store::default());
        let main = build(&store, 5, 1);
        let foreign = build_on(B256::repeat_byte(0x44), &store, 5, 1);
        let chain = seed_chain(store.clone());
        let stored = |head: B256| SeedInputs {
            head: Some(head),
            chain_has_blocks: true,
            ..Default::default()
        };
        assert_eq!(seed(&SeedInputs::default(), &chain).marker, genesis());
        assert_eq!(seed(&stored(main[5]), &chain).marker, genesis());
        let unknown = Marker::Unavailable;
        assert_eq!(seed(&stored(foreign[5]), &chain).marker, unknown);
        let mut carries = seed_chain(store.clone());
        let mut forged = h2_commit_qc(1, main[1]);
        forged.view = 7;
        carries.embedded.insert(main[2], forged);
        assert_eq!(seed(&stored(main[5]), &carries).marker, unknown);
        let headless = SeedInputs {
            chain_has_blocks: true,
            ..Default::default()
        };
        assert_eq!(seed(&headless, &chain).marker, unknown);
    }

    /// A header below the stored head is missing at the start: votes wait, it is
    /// the block to fetch whatever is voted on, and the walk goes on when it is
    /// here.
    #[test]
    fn a_header_that_comes_after_the_start_lets_the_genesis_walk_go_on() {
        let store = Arc::new(Store::default());
        let main = build(&store, 6, 1);
        let raw = store.remove(&main[2]).unwrap();
        let inputs = SeedInputs {
            head: Some(main[5]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let head = main[5];
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_reseed(identity(), set())
            .with_store_head(Box::new(move || Some((5, head))));
        assert_eq!(resolver.missing_link(B256::ZERO, None), Some((main[2], 0)));
        assert_eq!(
            resolver.verdict(main[1], None),
            Verdict::Wait(Wait::MissingLink)
        );
        store.put(main[2], raw.to_vec());
        assert_eq!(resolver.missing_link(B256::ZERO, None), None);
        assert_eq!(resolver.verdict(main[6], None), Verdict::Allow);
        assert_eq!(resolver.child_verdict(main[5]), Verdict::Allow);
    }

    /// Ruling 60, start rule: genesis is the committed head only when nothing
    /// names a commit. A Round-1 lock names none; a source that cannot be read
    /// or does not verify is "not known" and waits, also on an empty store.
    #[test]
    fn a_source_that_does_not_read_is_not_an_absent_one() {
        let store = Arc::new(Store::default());
        let main = build(&store, 5, 1);
        let chain = seed_chain(store);
        let signed = SeedInputs {
            lock: Some(vote_domain_qc(1, main[1])),
            ..Default::default()
        };
        assert_eq!(seed(&signed, &chain).marker, genesis());
        let bad = || vote_domain_qc(2, main[2]);
        for inputs in [
            SeedInputs {
                marker: Some(Err("checksum mismatch".into())),
                ..Default::default()
            },
            SeedInputs {
                marker: Some(Ok(bad())),
                ..Default::default()
            },
            SeedInputs {
                snapshot_commit: Some(bad()),
                ..Default::default()
            },
            SeedInputs {
                cp1_anchor: Some(bad().into()),
                ..Default::default()
            },
        ] {
            assert_eq!(
                seed(&inputs, &chain).marker,
                Marker::Unavailable,
                "{inputs:?}"
            );
        }
    }

    /// A source that cannot be read or verified beside a verified one, higher or
    /// lower, the node's own or a stored header's: skipped, no wait.
    #[test]
    fn a_bad_source_beside_a_verified_one_holds_nothing() {
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let mut chain = seed_chain(store);
        chain.embedded.insert(main[11], h2_commit_qc(10, main[10]));
        let bad_anchor = |view| AnchorRecord {
            height: None,
            view,
            qc: Err("not a hex string".into()),
        };
        let base = |head: usize| SeedInputs {
            head: Some(main[head]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let bad = [
            SeedInputs {
                cp1_anchor: Some(bad_anchor(Some(9))),
                ..base(9)
            },
            SeedInputs {
                cp1_anchor: Some(vote_domain_qc(9, main[9]).into()),
                ..base(9)
            },
            SeedInputs {
                marker: Some(Err("checksum mismatch".into())),
                ..base(9)
            },
        ];
        for inputs in bad {
            assert_eq!(seed(&inputs, &chain).marker, Marker::Unavailable);
            let own = SeedInputs {
                snapshot_commit: Some(commit_qc(8, main[8])),
                ..inputs.clone()
            };
            let got = seed(&own, &chain);
            assert_eq!(got.marker, at(&main, 8));
            assert_eq!(got.skipped.len(), 1);
            let carried = SeedInputs {
                head: Some(main[12]),
                ..inputs
            };
            assert_eq!(seed(&carried, &chain).marker, at(&main, 10));
        }
    }

    /// The anchor's own header is missing, its record names the height: C's
    /// ancestor there is the anchor's block, or votes wait for the header, which
    /// decides. The record alone writes no flag.
    #[test]
    fn an_anchor_without_its_header_is_placed_by_its_height() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let other = B256::repeat_byte(0x77);
        for (block, height, expected) in [
            (main[12], Some(12), Some(at(&main, 28))),
            (other, Some(12), None),
            (other, None, Some(at(&main, 28))),
            (other, Some(29), Some(at(&main, 28))),
        ] {
            let raw = store.remove(&block);
            let anchor = vec![(SeedSource::Cp1Anchor, commit_qc(12, block))];
            let resolver = MarkerResolver::new(at(&main, 28), seed_chain(store.clone()))
                .with_anchor_height(height)
                .with_seed_sources(anchor);
            assert!(!resolver.diverged());
            for _ in 0..3 {
                let verdict = resolver.verdict(main[29], None);
                match expected {
                    Some(_) => assert_eq!(verdict, Verdict::Allow),
                    None => assert_eq!(verdict, Verdict::Wait(Wait::MissingLink)),
                }
            }
            let undecided = block == other;
            assert_eq!(locked(&resolver.below).len(), usize::from(undecided));
            if let Some(raw) = raw {
                store.put(block, raw.to_vec());
            }
        }
        // A true anchor whose recorded height is off by one: the header comes and
        // votes go on. One on another chain: the header gives the alarm.
        let fork = build(&store, 30, 2);
        let far = build(&store, MAX_WALK + 100, 3);
        for (chain, top, anchor) in [
            (&main, 28, main[12]),
            (&far, far.len() - 2, far[12]),
            (&main, 28, fork[12]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
            let raw = store.remove(&anchor).unwrap();
            let resolver = MarkerResolver::new(at(chain, top), seed_chain(store.clone()))
                .with_anchor_height(Some(13))
                .with_divergence_flag(flag.clone())
                .with_seed_sources(vec![(SeedSource::Cp1Anchor, commit_qc(12, anchor))]);
            for _ in 0..4 {
                let _ = resolver.redecide_pending();
            }
            for _ in 0..4 {
                let held = resolver.verdict(chain[top + 1], None);
                assert_eq!(held, Verdict::Wait(Wait::MissingLink));
            }
            assert!(!flag.exists() && !resolver.diverged());
            assert_eq!(resolver.missing_link(B256::ZERO, None), Some((anchor, 12)));
            store.put(anchor, raw.to_vec());
            for _ in 0..4 {
                let _ = resolver.redecide_pending();
            }
            let on_chain = chain[12] == anchor;
            assert_eq!(flag.exists(), !on_chain);
            let after = resolver.verdict(chain[top + 1], None);
            assert_eq!(after == Verdict::Allow, on_chain);
        }
    }

    /// The search for a missing header runs on every tick: a walk that was gone
    /// through is not taken again, for the held vote's block and the lock's.
    #[test]
    fn a_decided_search_for_a_missing_header_is_kept() {
        let store = Arc::new(Store::default());
        let main = build(&store, 1000, 1);
        let fork = build(&store, 900, 2);
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (count, headers) = (Arc::clone(&reads), store.clone());
        let chain = SeedChain {
            links: HashBoundLinks::new(Box::new(move |hash: &B256| {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                headers.0.lock().unwrap().get(hash).cloned()
            })),
            embedded: HashMap::new(),
        };
        let resolver = MarkerResolver::new(genesis(), chain);
        let took = |block| {
            reads.store(0, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(resolver.missing_link(block, None), None);
            reads.load(std::sync::atomic::Ordering::Relaxed)
        };
        assert!(took(main[999]) > 900);
        assert!(took(fork[900]) > 800);
        for block in [main[999], fork[900], main[1000]] {
            assert!(took(block) < 5, "{block}");
        }
        // A gap is named again, and gone when the header is here.
        let raw = store.remove(&main[500]).unwrap();
        let resolver = MarkerResolver::new(genesis(), seed_chain(store.clone()));
        for _ in 0..2 {
            let missing = resolver.missing_link(main[999], None);
            assert_eq!(missing, Some((main[500], 0)));
        }
        store.put(main[500], raw.to_vec());
        assert_eq!(resolver.missing_link(main[999], None), None);
    }

    /// Fixed bytes of the marker and the snapshot as they are written now: each
    /// must be read and must verify as the commit it names. A red test here is a
    /// changed format: nodes with the old files would wait.
    #[test]
    fn the_stored_formats_are_still_read_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let marker = include_str!("../testdata/start-sources/committed_head.hex").trim();
        std::fs::write(
            crate::persistence::committed_head_path(&vote_log),
            hex::decode(marker).unwrap(),
        )
        .unwrap();
        let snapshot = dir.path().join("consensus_state.json");
        let text = include_str!("../testdata/start-sources/consensus_state.json");
        std::fs::write(&snapshot, text).unwrap();
        let chain = seed_chain(Arc::new(Store::default()));
        for (inputs, source, view) in [
            (
                SeedInputs {
                    marker: crate::persistence::load_committed_head(&vote_log)
                        .map_err(|error| error.to_string())
                        .transpose(),
                    ..Default::default()
                },
                SeedSource::Marker,
                41,
            ),
            (
                SeedInputs {
                    snapshot_commit: crate::persistence::load_consensus_state(&snapshot)
                        .unwrap()
                        .map(|snapshot| snapshot.last_committed_qc),
                    ..Default::default()
                },
                SeedSource::SnapshotCommit,
                40,
            ),
        ] {
            let got = seed(&inputs, &chain);
            assert_eq!(got.source, Some(source), "{:?}", got.skipped);
            let hash = B256::repeat_byte(view as u8);
            assert_eq!(got.marker, Marker::Committed { hash, view });
        }
    }

    /// The vote record and the lock file, byte for byte as today's code writes
    /// them, are read and written the same.
    #[test]
    fn the_stored_vote_record_and_lock_file_are_still_read() {
        use crate::persistence as p;
        use n42_consensus::VoteLogWriter;
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let record = hex::decode(
            "2a000000000000002900000000000000\
             2b000000000000002800000000000000",
        )
        .unwrap();
        let bytes =
            hex::decode(include_str!("../testdata/start-sources/locked_qc.hex").trim()).unwrap();
        std::fs::write(&vote_log, &record).unwrap();
        std::fs::write(p::durable_lock_path(&vote_log), &bytes).unwrap();
        let read = p::load_vote_log(&vote_log).unwrap();
        assert_eq!(
            (read.last_voted_view, read.last_commit_voted_view),
            (42, 41)
        );
        assert_eq!((read.last_timeout_view, read.vote_floor), (43, 40));
        let lock = p::load_durable_lock(&vote_log).unwrap().unwrap();
        assert_eq!(lock, vote_domain_qc(41, B256::repeat_byte(41)));

        let again = dir.path().join("again");
        std::fs::create_dir(&again).unwrap();
        let again = again.join("vote_log.bin");
        let log = p::FileVoteLog::open(again.clone()).unwrap();
        log.record_lock(&lock).unwrap();
        log.record_vote(42).unwrap();
        log.record_commit_vote(41).unwrap();
        log.record_timeout(43).unwrap();
        log.record_vote_floor(40).unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), record);
        assert_eq!(std::fs::read(p::durable_lock_path(&again)).unwrap(), bytes);
    }

    /// The marker cannot be read. Beside a verified lower commit the start goes on
    /// from that one. Alone, the first commit seen is C.
    #[test]
    fn an_unreadable_marker_waits_only_while_no_commit_verifies() {
        for conflict in [false, true] {
            let store = Arc::new(Store::default());
            let main = build(&store, 12, 1);
            let fork = build(&store, 12, 2);
            let mut chain = seed_chain(store.clone());
            chain.embedded.insert(main[6], h2_commit_qc(5, main[5]));
            let known = if conflict { fork[8] } else { main[8] };
            let inputs = SeedInputs {
                marker: Some(Err("checksum mismatch".into())),
                snapshot_commit: Some(commit_qc(8, known)),
                head: Some(main[9]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(
                got.marker,
                Marker::Committed {
                    hash: known,
                    view: 8
                }
            );
            assert_eq!(got.skipped.len(), 1);
            let resolver = MarkerResolver::new(got.marker, chain).with_seed_sources(got.others);
            assert_eq!(resolver.diverged(), conflict, "the stored header's commit");
            if !conflict {
                assert_eq!(resolver.verdict(main[10], None), Verdict::Allow);
            }
        }
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let inputs = SeedInputs {
            marker: Some(Err("checksum mismatch".into())),
            head: Some(main[9]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store)).with_real_interval();
        assert_eq!(
            resolver.verdict(main[11], None),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
        let commit = commit_qc(10, main[10]);
        assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Extends);
        resolver.advance(main[10], 10);
        assert_eq!(resolver.verdict(main[11], None), Verdict::Allow);
    }

    /// The highest source's header comes less than an interval after a re-decide:
    /// the marker on the other chain is found before the first vote or build is
    /// allowed.
    #[test]
    fn a_first_check_is_not_put_off_by_the_interval() {
        for build_first in [false, true] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let fork = build(&store, 30, 3);
            let raw = store.remove(&fork[26]).unwrap();
            let marker = vec![(SeedSource::Marker, commit_qc(20, main[20]))];
            let resolver = MarkerResolver::new(at(&fork, 26), seed_chain(store.clone()))
                .with_real_interval()
                .with_seed_sources(marker);
            assert!(resolver.redecide_pending().is_empty());
            store.put(fork[26], raw.to_vec());
            let verdict = if build_first {
                resolver.child_verdict(fork[26])
            } else {
                resolver.verdict(fork[27], None)
            };
            assert_eq!(verdict, Verdict::Refuse(Refuse::Diverged));
        }
    }

    /// A commit proved by a stored header is a source beside a higher one: on
    /// another chain it is the divergence.
    #[test]
    fn a_lower_commit_in_a_stored_header_is_checked_too() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 2);
        let mut chain = seed_chain(store.clone());
        chain.embedded.insert(fork[16], h2_commit_qc(15, fork[15]));
        for (head, same_chain) in [(main[25], true), (fork[25], false)] {
            let inputs = SeedInputs {
                marker: Some(Ok(commit_qc(20, main[20]))),
                head: Some(head),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(got.marker, at(&main, 20));
            let links = seed_chain(store.clone());
            let resolver = MarkerResolver::new(got.marker, links).with_seed_sources(got.others);
            assert_eq!(resolver.marker() == at(&main, 20), same_chain);
        }
    }

    /// A check stopped at a missing header names it for the fetch and goes on
    /// when it is here, before the next verdict.
    #[test]
    fn a_check_stopped_at_a_missing_header_names_it_and_goes_on() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let raw = store.remove(&main[15]).unwrap();
        let unknown = B256::repeat_byte(0x77);
        let marker = vec![
            (SeedSource::Marker, commit_qc(10, main[10])),
            (SeedSource::Cp1Anchor, commit_qc(9, unknown)),
        ];
        let resolver =
            MarkerResolver::new(at(&main, 20), seed_chain(store.clone())).with_seed_sources(marker);
        assert_eq!(resolver.verdict(main[21], None), Verdict::Allow);
        assert_eq!(resolver.missing_link(main[21], None), None);
        assert_eq!(resolver.missing_link(B256::ZERO, None), Some((main[15], 0)));
        assert!(locked(&resolver.below)[0].stopped_at.is_some(), "said");
        store.put(main[15], raw.to_vec());
        assert_eq!(resolver.verdict(main[21], None), Verdict::Allow);
        assert_eq!(locked(&resolver.below).len(), 1);
        assert_eq!(resolver.missing_link(B256::ZERO, None), Some((unknown, 9)));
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
                cp1_anchor: Some(commit_qc(1000 + k, q).into()),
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
            assert_eq!(resolver.verdict(child, Some(q)), Verdict::Allow);
            assert_eq!(
                resolver.verdict(child, None),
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
