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

use crate::stop_lines::{FORK_EVIDENCE_UNWRITTEN, FORK_UNWRITTEN, FOUND_FORK};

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

/// The least interval between two tries to write a flag that is not on disk.
const FLAG_RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The least interval between two looks for CommitQCs in the headers of the
/// newest block and of the lock's block, while a commit is known.
const HEADER_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Placed commits remembered, so that a late copy costs no walk.
const SETTLED_KEPT: usize = 64;

/// The most lower commits compared at a time, and how many links apart two of them
/// may be to count as one.
const CARRIED_KEPT: usize = 64;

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
    /// A commit found below the stored head that became C here, or the start's C, for
    /// the engine.
    placed: std::sync::Mutex<Option<QuorumCertificate>>,
    /// [`CommittedHeadResolver::commits_held`].
    held: std::sync::atomic::AtomicU64,
    /// The height in the CP1 anchor record: places the anchor while its own
    /// header is missing.
    anchor_height: Option<u64>,
    /// The last walk to genesis from the store head.
    store_walk: std::sync::Mutex<Option<GenesisWalk>>,
    /// Verified start sources not placed against C yet. They never hold a
    /// vote; one seen on another chain records the divergence.
    below: std::sync::Mutex<Vec<BelowCheck>>,
    /// Every block with a verified commit of its own, at most [`SETTLED_KEPT`]
    /// beside C and the waiting ones.
    certified: std::sync::Mutex<std::collections::BTreeMap<B256, Certified>>,
    /// The waiting commits in their file, as `(view, block)`; `None` before the first look.
    waiting_on_disk: std::sync::Mutex<Option<Vec<(u64, B256)>>>,
    /// When a write of that file last failed.
    waiting_failed_at: std::sync::Mutex<Option<std::time::Instant>>,
    waiting_logged_at: std::sync::atomic::AtomicU64,
    /// The start could not read the file, and it is still in its place.
    waiting_unread: std::sync::atomic::AtomicBool,
    /// Where a divergence is recorded so that it survives a restart.
    divergence_flag: Option<std::path::PathBuf>,
    /// The divergence flag is on disk, synced (written here or found at
    /// start).
    divergence_on_disk: std::sync::atomic::AtomicBool,
    /// A flag whose write failed: tried again at the next commit and once a
    /// minute.
    unwritten_flag: std::sync::Mutex<Option<DivergenceFlag>>,
    /// When the flag was last tried again after a failed write.
    flag_tried_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// Unix seconds of the last "could not write the flag" ERROR.
    unwritten_logged_at: std::sync::atomic::AtomicU64,
    /// 12-17 ruling: verified commits whose relation to C is not decided
    /// yet, by view: the engine's own, those in headers here and those that
    /// peers sent. At most [`PENDING_COMMITS_MAX`].
    pending: std::sync::Mutex<std::collections::BTreeMap<u64, PendingCommit>>,
    /// Unix seconds of the last per-minute "pending too long" ERROR.
    pending_logged_at: std::sync::atomic::AtomicU64,
    /// The same for a waiting commit that the voted chain passes by.
    passed_by_logged_at: std::sync::atomic::AtomicU64,
    /// The same for a lock that stands lower than a commit, beside its chain.
    lower_lock_logged_at: std::sync::atomic::AtomicU64,
    /// The header that every vote waits for, since when, and when it was last said.
    missing_since: std::sync::Mutex<Option<(B256, std::time::Instant)>>,
    missing_logged_at: std::sync::atomic::AtomicU64,
    /// [`REDECIDE_EVERY`]; zero in most tests.
    redecide_every: std::time::Duration,
    /// When the last re-decide ran.
    redecided_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// The last commits shown to be C or its ancestors, as `(view, block)`: a
    /// late copy of one costs no walk.
    settled: std::sync::Mutex<std::collections::VecDeque<(u64, B256)>>,
    /// The last commit this node carried out, for the ERROR line of a found fork.
    carried_out: std::sync::Mutex<Option<(u64, B256)>>,
    /// The node's execution head.
    execution_head: std::sync::Mutex<Option<B256>>,
    /// A committed or known block, and the last lower commit of a header shown to be
    /// on its chain.
    carried_on: std::sync::Mutex<Option<(B256, B256)>>,
    /// Whose turn it is among the lower commits without a header.
    asked: std::sync::atomic::AtomicUsize,
}

/// A block's own verified commits of the lowest and the highest view, and its header.
#[derive(Debug)]
struct Certified {
    low: QuorumCertificate,
    high: QuorumCertificate,
    link: Option<Link>,
}

/// Commit K, the certificate of a higher view for B, B's lower one if that shows it, and
/// why B is not above K: B's header says so, or B has a commit below K's view too. The
/// views are those of the certificates.
fn not_above(
    k: &Certified,
    b: &Certified,
) -> Option<(
    QuorumCertificate,
    QuorumCertificate,
    Option<QuorumCertificate>,
    &'static str,
)> {
    let block = k.low.block_hash;
    if b.low.block_hash == block || k.low.view >= b.high.view {
        return None;
    }
    if let (Some(at), Some(to)) = (k.link, b.link)
        && (to.height <= at.height || to.height == at.height + 1 && to.parent != block)
    {
        return Some((k.low.clone(), b.high.clone(), None, "higher_view_not_above"));
    }
    let between = |qc: &&QuorumCertificate| b.low.view < qc.view && qc.view < b.high.view;
    let k = [&k.low, &k.high].into_iter().find(between)?;
    let low = Some(b.low.clone());
    Some((
        k.clone(),
        b.high.clone(),
        low,
        "between_two_commits_of_one_block",
    ))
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
    /// A higher waiting commit's chain does not lead through it: votes wait until it is
    /// decided, or C has a higher view.
    suspect: bool,
    /// How far C's chain was looked through for it while its header is missing.
    over: Option<OverView>,
    /// Its way to C is through, and a lower waiting commit is not on it.
    beside: bool,
    /// The highest one when C moved below it: never the one that a full list loses.
    kept: bool,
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
            "verified commit kept until headers place it; votes on a block wait \
             until it is shown to be on its chain (ruling 60)"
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

/// Where [`MarkerResolver::is_among`] stopped, and the first commit with a certificate of
/// a lower view that a header on the way carries, or `block` itself when the search has
/// gone past one that was placed later.
#[derive(Debug, Clone, Copy)]
struct OverView {
    block: B256,
    height: u64,
    lower: Option<B256>,
}

/// The most signatures one call of [`MarkerResolver::is_among`] checks.
const OVER_CHECKS: u32 = 8;

/// A start source below C (see [`MarkerResolver::with_seed_sources`]) or a commit
/// below the known one (see [`MarkerResolver::check_lower`]), placed
/// against `head`: the C of the start, or the first one after it.
#[derive(Debug, Clone)]
struct BelowCheck {
    source: SeedSource,
    qc: QuorumCertificate,
    /// From a stored header: checked before it counts against `head`.
    unverified: bool,
    head: Option<B256>,
    cursor: Option<WalkCursor>,
    /// Headers walked so far.
    headers: u64,
    /// It had no turn yet, or the last one stopped at a missing header.
    waiting: bool,
    /// When its last "stopped at a missing header" line was written.
    stopped_at: Option<std::time::Instant>,
    /// Another block is at the height the anchor's record names: said once.
    by_record: bool,
    /// The view of `head`.
    head_view: Option<u64>,
    /// How far C's chain was looked through for it while its header is missing.
    over: Option<OverView>,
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
            placed: Default::default(),
            held: Default::default(),
            anchor_height: None,
            store_walk: Default::default(),
            below: Default::default(),
            redecide_every: if cfg!(test) {
                std::time::Duration::ZERO
            } else {
                REDECIDE_EVERY
            },
            certified: Default::default(),
            waiting_on_disk: Default::default(),
            waiting_failed_at: Default::default(),
            waiting_logged_at: Default::default(),
            waiting_unread: Default::default(),
            divergence_flag: None,
            divergence_on_disk: std::sync::atomic::AtomicBool::new(false),
            unwritten_flag: std::sync::Mutex::new(None),
            flag_tried_at: Default::default(),
            unwritten_logged_at: std::sync::atomic::AtomicU64::new(0),
            pending: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            pending_logged_at: std::sync::atomic::AtomicU64::new(0),
            passed_by_logged_at: std::sync::atomic::AtomicU64::new(0),
            lower_lock_logged_at: Default::default(),
            missing_since: Default::default(),
            missing_logged_at: Default::default(),
            redecided_at: std::sync::Mutex::new(None),
            settled: Default::default(),
            carried_on: Default::default(),
            carried_out: Default::default(),
            execution_head: Default::default(),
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

    /// The start could not read the file of the waiting commits: before the first write it
    /// is read once more, and moved aside if that fails too.
    pub fn with_unread_waiting_file(self, unread: bool) -> Self {
        self.waiting_unread
            .store(unread, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// The persistent divergence flag (beside the marker file).
    pub fn with_divergence_flag(mut self, path: std::path::PathBuf) -> Self {
        self.divergence_on_disk.store(
            path.exists() || evidence_file(&path).exists(),
            std::sync::atomic::Ordering::SeqCst,
        );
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
    /// it becomes C: no view and no height drops it. A vote waits
    /// for each of them ([`Self::settle`]). Over the bound the one below the
    /// highest is lost, with an ERROR line: that costs an alarm, not a vote. One that
    /// C moved under is not lost while its view is above C's. A suspect one holds
    /// every vote, so another is lost before it. Another block at a held commit's
    /// view is the fork alarm. `waits_for` is why it has no place; `None` for one
    /// that the next re-decide looks at first.
    fn hold_pending(
        &self,
        qc: &QuorumCertificate,
        waits_for: Option<&'static str>,
        cursor: Option<WalkCursor>,
    ) {
        let (c, c_view) = match self.marker() {
            Marker::Committed { hash, view } => (Some(hash), view),
            Marker::Genesis { hash } => (Some(hash), 0),
            _ => (None, 0),
        };
        let mut pending = self.pending_map();
        if let Some(held) = pending.get(&qc.view).map(|entry| entry.qc.clone()) {
            drop(pending);
            if held.block_hash != qc.block_hash {
                self.record_two_in_one_view(&held, qc);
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
            over: None,
            beside: false,
            kept: false,
        };
        if waits_for.is_some() {
            entry.tell();
        }
        pending.insert(qc.view, entry);
        self.held.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let between = || pending.values().rev().skip(1).take(PENDING_COMMITS_MAX - 1);
        let lost = between()
            .find(|entry| entry.qc.view < c_view || !entry.suspect && !entry.kept)
            .or_else(|| between().find(|entry| !entry.kept))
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

    /// `block` is C or its ancestor. A search for a commit of a higher view that has gone
    /// past it is through (see [`Self::is_among`]): no header is walked again.
    fn note_settled(&self, view: u64, block: B256) {
        {
            let mut settled = locked(&self.settled);
            if settled.contains(&(view, block)) {
                return;
            }
            settled.push_front((view, block));
            settled.truncate(SETTLED_KEPT);
        }
        let height = self.links.link(block).map(|link| link.height);
        let end = |of: u64, over: &mut Option<OverView>| {
            if let Some(at) = over
                .as_mut()
                .filter(|at| of > view && Some(at.height) < height)
            {
                at.lower = Some(at.block);
            }
        };
        for entry in self.pending_map().values_mut() {
            end(entry.qc.view, &mut entry.over);
        }
        for check in locked(&self.below).iter_mut() {
            end(check.qc.view, &mut check.over);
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

    /// Keeps `qc` as its block's own commit and compares it with the others.
    fn note_certified(&self, qc: &QuorumCertificate) {
        {
            let mut all = locked(&self.certified);
            let at = all.entry(qc.block_hash).or_insert_with(|| Certified {
                low: qc.clone(),
                high: qc.clone(),
                link: None,
            });
            if qc.view < at.low.view {
                at.low = qc.clone();
            } else if qc.view > at.high.view {
                at.high = qc.clone();
            }
        }
        self.compare_certified(Some(qc.block_hash));
        // C, the waiting ones and this one stay.
        let mut kept: std::collections::HashSet<B256> =
            (self.pending_map().values().map(|entry| entry.qc.block_hash)).collect();
        kept.insert(qc.block_hash);
        if let Marker::Committed { hash, .. } = self.marker() {
            kept.insert(hash);
        }
        let mut all = locked(&self.certified);
        let over = all.len().saturating_sub(SETTLED_KEPT);
        if over == 0 {
            return;
        }
        let mut rest: Vec<(u64, B256)> = (all.iter())
            .filter(|(hash, _)| !kept.contains(*hash))
            .map(|(hash, at)| (at.high.view, *hash))
            .collect();
        rest.sort_unstable();
        for (_, oldest) in rest.into_iter().take(over) {
            all.remove(&oldest);
        }
    }

    /// The certificates of the commits that wait, the start's lower sources included, and of
    /// C while there are any: of each block the lowest and the highest.
    fn waiting_now(&self) -> Vec<QuorumCertificate> {
        // One that has its place is the marker next: not written here and out again.
        let base = match self.marker() {
            Marker::Committed { hash, .. } => hash,
            _ => B256::ZERO,
        };
        let mut waiting: Vec<QuorumCertificate> = (self.pending_map().values())
            .filter(|entry| entry.extends != Some(base))
            .map(|entry| entry.qc.clone())
            .collect();
        // The anchor has a record of its own; what a header carries is found there again.
        waiting.extend(
            (locked(&self.below).iter())
                .filter(|check| !check.unverified && check.source != SeedSource::Cp1Anchor)
                .map(|check| check.qc.clone()),
        );
        if waiting.is_empty() {
            return waiting;
        }
        let mut blocks: std::collections::BTreeSet<B256> =
            waiting.iter().map(|qc| qc.block_hash).collect();
        if let Marker::Committed { hash, .. } = self.marker() {
            blocks.insert(hash);
        }
        let all = locked(&self.certified);
        for at in blocks.iter().filter_map(|block| all.get(block)) {
            waiting.extend([at.low.clone(), at.high.clone()]);
        }
        drop(all);
        waiting.sort_by_key(|qc| (qc.view, qc.block_hash));
        waiting.dedup_by_key(|qc| (qc.view, qc.block_hash));
        // No more than a start reads: the lowest go.
        let over = (waiting.len()).saturating_sub(crate::waiting_commits::WAITING_COMMITS_KEPT);
        waiting.drain(..over);
        waiting
    }

    /// A commit and a commit of a higher view for a block not above it are the fork. Looks
    /// at `noted` and at each block whose header has come.
    fn compare_certified(&self, noted: Option<B256>) {
        let mut all = locked(&self.certified);
        let mut changed: Vec<B256> = noted.into_iter().collect();
        for (hash, at) in all.iter_mut().filter(|(_, at)| at.link.is_none()) {
            at.link = self.links.link(*hash);
            changed.extend(at.link.map(|_| *hash));
        }
        let found = (changed.iter().filter_map(|hash| all.get(hash)))
            .find_map(|a| (all.values()).find_map(|b| not_above(a, b).or_else(|| not_above(b, a))));
        drop(all);
        if let Some((k, b, low, why)) = found {
            let c = matches!(self.marker(), Marker::Committed { hash, .. } if hash == b.block_hash);
            let (held, qc) = if c { (&b, &k) } else { (&k, &b) };
            let head = (held.block_hash, held.view);
            self.record_certificates(head, Some(held), low.as_ref(), qc, why);
        }
    }

    /// The same with the lock, a Round-1 certificate: no fork is recorded, one ERROR line a
    /// minute names both. The rules for a vote stay as they are.
    fn tell_lock_not_above(&self) {
        let Some(lock) = locked(&self.lock).clone() else {
            return;
        };
        if matches!(self.marker(), Marker::Diverged { .. }) {
            return;
        }
        let all = locked(&self.certified);
        let low = all
            .get(&lock.block_hash)
            .map_or(&lock, |at| &at.low)
            .clone();
        let link = self.links.link(lock.block_hash);
        let lock = Certified {
            low,
            high: lock,
            link,
        };
        if let Some((k, lock, _, why)) = all.values().find_map(|k| not_above(k, &lock))
            && once_a_minute(&self.lower_lock_logged_at)
        {
            tracing::error!(
                target: "n42::cl::committed_head",
                view = k.view,
                block_hash = %k.block_hash,
                lock_view = lock.view,
                lock = %lock.block_hash,
                why,
                "the lock is of a higher view than a verified commit and its block is not \
                 above it: no vote for a block beside the commit (ruling 60)"
            );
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
    /// from another verified commit's.
    fn record_conflict(
        &self,
        head: B256,
        head_view: u64,
        qc: &QuorumCertificate,
        reason: &'static str,
    ) {
        let held = locked(&self.certified).get(&head).map(|at| {
            if at.low.view == head_view {
                at.low.clone()
            } else {
                at.high.clone()
            }
        });
        let head_view = held.as_ref().map_or(head_view, |held| held.view);
        self.record_certificates((head, head_view), held.as_ref(), None, qc, reason);
    }

    fn record_two_in_one_view(&self, held: &QuorumCertificate, qc: &QuorumCertificate) {
        let head = (held.block_hash, held.view);
        self.record_certificates(head, Some(held), None, qc, "two_blocks_in_one_view");
    }

    /// `held` is the certificate of `head`, `low` a lower one of the block that has two.
    fn record_certificates(
        &self,
        (head, head_view): (B256, u64),
        held: Option<&QuorumCertificate>,
        low: Option<&QuorumCertificate>,
        qc: &QuorumCertificate,
        reason: &'static str,
    ) {
        if matches!(self.marker(), Marker::Diverged { .. }) {
            return;
        }
        let full =
            |qc: &QuorumCertificate| bincode::serialize(qc).map(hex::encode).unwrap_or_default();
        let height = |hash| self.links.link(hash).map(|link| link.height);
        let flag = DivergenceFlag {
            head,
            head_height: height(head),
            head_view,
            commit: qc.block_hash,
            commit_height: height(qc.block_hash),
            commit_view: qc.view,
            reason: reason.to_string(),
            commit_qc_bincode_hex: full(qc),
            head_qc_bincode_hex: held.map(full).unwrap_or_default(),
            low_qc_bincode_hex: low.map(full).unwrap_or_default(),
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
            // What had moved for the other chain before this was known.
            lock = ?locked(&self.lock).as_ref().map(|lock| (lock.view, lock.block_hash)),
            last_commit = ?*locked(&self.carried_out),
            execution_head = ?*locked(&self.execution_head),
            flag = ?self.divergence_flag,
            evidence = ?self.divergence_flag.as_deref().map(evidence_file),
            flag_written = written,
            "{FOUND_FORK}: verified certificates are on two chains. This node \
             signs nothing; it goes on receiving and serving. Moving the flag file does not \
             free it: the evidence file halts it at the next start too (devlog-283 point 3)"
        );
    }

    fn unwritten(&self) -> std::sync::MutexGuard<'_, Option<DivergenceFlag>> {
        self.unwritten_flag
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes the evidence and then the flag, the same in both, while one of them is not
    /// on disk; returns whether one is. A resolver without a flag path records nothing
    /// durable.
    fn write_flag_if_unwritten(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let mut unwritten = self.unwritten();
        if let (Some(path), Some(flag)) = (self.divergence_flag.as_deref(), unwritten.as_ref()) {
            let noted = note_fork(path, Some(flag));
            let evidence = write_divergence_flag(&evidence_file(path), flag);
            if evidence.is_ok() {
                crate::qualification_abort_at("fork_evidence_persisted");
            }
            let halt = write_divergence_flag(path, flag);
            if evidence.is_ok() || halt.is_ok() {
                self.divergence_on_disk.store(true, SeqCst);
                crate::qualification_abort_at("divergence_flag_persisted");
            }
            match evidence.and(halt).and(noted) {
                Ok(()) => *unwritten = None,
                Err(error) if once_a_minute(&self.unwritten_logged_at) => tracing::error!(
                    target: "n42::cl::committed_head",
                    %error,
                    flag = %path.display(),
                    evidence = %evidence_file(path).display(),
                    "{FORK_UNWRITTEN}, tried again: do \
                     not restart this node; the conflicting commit is kept out of the durable lock"
                ),
                Err(_) => {}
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
    /// Whether a restart now would lose a fork found here, or a waiting commit whose file
    /// could not be written.
    pub fn evidence_unwritten(&self) -> bool {
        if self.diverged() || self.unwritten().is_some() {
            let on_disk = &self.divergence_on_disk;
            return self.unwritten().is_some()
                && !on_disk.load(std::sync::atomic::Ordering::SeqCst);
        }
        if locked(&self.waiting_failed_at).is_none() {
            return false;
        }
        let waiting = self.waiting_now();
        let names = waiting.iter().map(|qc| (qc.view, qc.block_hash));
        !locked(&self.waiting_on_disk)
            .as_ref()
            .is_some_and(|on_disk| names.eq(on_disk.iter().copied()))
    }

    /// A flag that could not be written is tried again, at most once a second, on the
    /// re-check tick and before each verdict.
    fn retry_flag(&self) {
        if self.unwritten().is_none() {
            return;
        }
        {
            let mut tried = locked(&self.flag_tried_at);
            if tried.is_some_and(|at| at.elapsed() < FLAG_RETRY_EVERY) {
                return;
            }
            *tried = Some(std::time::Instant::now());
        }
        self.write_flag_if_unwritten();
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
                *locked(&self.placed) = Some(qc);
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
    /// goes; any other waits, also one on the lock's block: a Round-1 certificate of
    /// a higher view does not show that the commit is on its chain.
    fn settle(&self, verdict: Verdict, block: B256, parent: Option<B256>) -> Verdict {
        use n42_consensus::committed_head::Wait as W;
        let marker = self.marker();
        if matches!(verdict, Verdict::Refuse(_)) || marker == Marker::Unavailable {
            return verdict;
        }
        // One of a lower view than C's holds nothing: it is C's ancestor, or the fork
        // lies behind C already.
        let c_view = self.committed_view().unwrap_or(0);
        let held = (self.pending_map())
            .range(c_view + 1..)
            .any(|(_, entry)| entry.suspect);
        if held {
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
        // A link down to the head is missing: only what is shown to stand on it goes.
        if self.shown_to_extend(block, parent, commit) {
            return self.settle_lower(view, commit);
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
    /// decided. With a missing link the block waits: that header or the lower one's own
    /// decides.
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
                Err(wait) => return Verdict::Wait(wait),
            }
        }
        // The committed head, or genesis, comes last: a gap above it is not known to end
        // there, its own header here or not.
        let last = match self.marker() {
            Marker::Committed { hash, .. } | Marker::Genesis { hash } => hash,
            _ => return Verdict::Allow,
        };
        if !self.shown_to_extend(from, None, last) {
            return Verdict::Wait(if self.height_of(last).is_none() {
                W::HeadUnknown
            } else {
                W::MissingLink
            });
        }
        Verdict::Allow
    }

    /// Whether `qc`, whose way down to C is through, has to wait for a lower waiting
    /// commit. One that is not met on that way is on another chain, its header here or
    /// not: that is recorded. One that stands higher than `qc` is left to its headers.
    fn stands_beside(&self, qc: &QuorumCertificate, c_view: u64) -> bool {
        let lower: Vec<_> = self
            .pending_map()
            .range(c_view + 1..qc.view)
            .map(|(view, lower)| (*view, lower.qc.block_hash))
            .collect();
        let top = self.height_of(qc.block_hash);
        // From the highest one down: each walk goes on from the one before.
        for (view, block) in lower.into_iter().rev() {
            let met = match (top, self.height_of(block)) {
                (Some(top), Some(height)) if height > top => continue,
                (Some(top), Some(height)) => self
                    .descend(qc.block_hash, top, height, None)
                    .map(|reached| reached == block)
                    .map_err(|(wait, _)| wait),
                _ => self.met_on_the_way(qc.block_hash, None, block),
            };
            match met {
                Ok(true) => {}
                Ok(false) => {
                    self.record_conflict(block, view, qc, "other_chain");
                    return true;
                }
                Err(_) => {
                    if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                        entry.beside = true;
                        entry.extends = None;
                        entry.reason = "another_commit_waits";
                    }
                    return true;
                }
            }
        }
        if let Some(entry) = self.pending_map().get_mut(&qc.view) {
            entry.beside = false;
        }
        false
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
            Marker::Genesis { .. } => Some(0),
            Marker::Committed { hash, .. } => self.height_of(hash),
            _ => None,
        };
        let from = self.stored_from(block, parent);
        let (Some(head), Some((from, height))) = (head, from) else {
            let (Marker::Committed { hash, .. }, None, Some((from, height))) =
                (self.marker(), head, from)
            else {
                return Err(W::MissingLink);
            };
            // C's height is not known: the walk that looks for the commit has passed it
            // by only when it ends at C's own missing header.
            return match self.descend(from, height, 0, Some(commit)) {
                Ok(reached) if reached == commit => Ok(true),
                Err((W::MissingLink, at)) if at == hash => Ok(false),
                Err((wait, _)) => Err(wait),
                Ok(_) => Err(W::MissingLink),
            };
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

    /// The missing header each waiting commit is decided by, with its view: its own,
    /// or for a suspect or one of a lower view than C's the next one on its way.
    fn waiting_links(&self) -> Vec<(B256, u64)> {
        let c_view = self.committed_view().unwrap_or(0);
        let waiting: Vec<_> = self
            .pending_map()
            .values()
            .map(|entry| {
                let gap = entry.suspect || entry.qc.view < c_view;
                (entry.qc.view, entry.qc.block_hash, gap)
            })
            .collect();
        waiting
            .into_iter()
            .filter_map(|(view, hash, by_gap)| {
                if self.links.link(hash).is_none() {
                    return Some((hash, view));
                }
                let gap = by_gap.then(|| self.gap_to_c(hash)).flatten();
                gap.map(|gap| (gap, 0))
            })
            .collect()
    }

    /// The highest waiting commit's header, and every other time one of the others
    /// that are missing: nobody may have the highest one's.
    fn highest_or_another(
        &self,
        highest: B256,
        view: u64,
        block: B256,
        parent: Option<B256>,
        floor: Option<u64>,
    ) -> (B256, u64) {
        let start = match self.links.link(block) {
            Some(_) => block,
            None => parent.unwrap_or(block),
        };
        let on_the_way = floor
            .filter(|_| block != B256::ZERO)
            .and_then(|floor| self.gap(start, floor, None));
        let mut others: Vec<_> = on_the_way.map(|gap| (gap, 0)).into_iter().collect();
        others.extend(self.waiting_links());
        others.extend(
            locked(&self.below)
                .iter()
                .filter(|check| check.waiting)
                .find_map(|check| self.below_gap(check)),
        );
        others.retain(|(other, _)| *other != highest);
        self.in_turn(&others).unwrap_or((highest, view))
    }

    /// Every vote waits for this header: said after [`PENDING_ALERT_SECS`], once a minute.
    fn say_missing(&self, block: B256, view: u64) {
        let since = {
            let mut missing = locked(&self.missing_since);
            match *missing {
                Some((at, since)) if at == block => since,
                _ => missing.insert((block, std::time::Instant::now())).1,
            }
        };
        let waited = since.elapsed().as_secs();
        if waited >= PENDING_ALERT_SECS && once_a_minute(&self.missing_logged_at) {
            let remedy = match self.marker() {
                Marker::Committed { .. } => "none needed while a peer has it",
                _ => {
                    "a verified commit from a peer ends the wait too; else start again from a \
                     snapshot that carries a certificate for its block"
                }
            };
            tracing::error!(
                target: "n42::cl::committed_head",
                missing = %block,
                view,
                waited_s = waited,
                head = ?self.marker(),
                remedy,
                "votes and proposals wait for this header: without it the committed head has \
                 no place (ruling 60); it is asked for"
            );
        }
    }

    /// One of `links`, each as often as another, or `None` half of the time. The
    /// golden ratio's steps keep no pace with the turns of the peers that are asked.
    fn in_turn(&self, links: &[(B256, u64)]) -> Option<(B256, u64)> {
        if links.is_empty() {
            return None;
        }
        let turn = self
            .asked
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u64;
        let part = u128::from(turn.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let slot = ((part * 2 * links.len() as u128) >> 64) as usize;
        links.get(slot).copied()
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
    /// view: by headers. Two blocks in one view, or two chains: refused; a lock's block
    /// that stands lower than the commit and beside it waits.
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
            // An older block certified again: the commit stands on it. Another block
            // below the commit's height: its headers do not reach that height, so no
            // fork is recorded.
            (Some(top), Some(at)) => match self.descend(block, top, at, None) {
                Ok(reached) if reached != lock => return Verdict::Wait(W::PendingCommit),
                reached => reached.map(|_| block),
            },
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

    /// What a first commit is placed on under [`Marker::Genesis`], with its height:
    /// genesis, or while a header below the execution store's head is missing the lowest
    /// block which that chain names, as after an import. Votes wait for a commit then.
    fn first_base(
        &self,
        genesis: B256,
    ) -> Result<(B256, u64), n42_consensus::committed_head::Wait> {
        use n42_consensus::committed_head::Wait as W;
        let Some((_, head)) = (self.store_head.as_ref())
            .and_then(|store_head| store_head())
            .filter(|(height, _)| *height > 0)
        else {
            return Ok((genesis, 0));
        };
        match self.walk_to_genesis(head) {
            WalkEnd::Wait(W::MissingLink) => locked(&self.store_walk)
                .filter(|walk| walk.start == head)
                .map(|walk| (walk.block, walk.height))
                .ok_or(W::MissingLink),
            WalkEnd::Wait(wait) => Err(wait),
            _ => Ok((genesis, 0)),
        }
    }

    /// The place of a commit while none is placed: down to [`Self::first_base`] by headers
    /// under [`Marker::Genesis`], compared with the lower waiting ones, then against the
    /// lock. On an imported chain a lower one that cannot be compared holds nothing.
    fn first_place(&self, qc: &QuorumCertificate) -> Verdict {
        use n42_consensus::committed_head::Wait as W;
        if let Marker::Genesis { hash: genesis } = self.marker() {
            let (base, low) = match self.first_base(genesis) {
                Ok(base) => base,
                Err(wait) => return Verdict::Wait(wait),
            };
            let Some(height) = self.height_of(qc.block_hash).filter(|at| *at >= low) else {
                return Verdict::Wait(W::MissingLink);
            };
            match self.descend(qc.block_hash, height, low, None) {
                Ok(end) if end != base => return Verdict::Wait(W::HeadUnknown),
                Ok(_) => {
                    if self.stands_beside(qc, 0) && (low == 0 || self.diverged()) {
                        return Verdict::Wait(W::PendingCommit);
                    }
                }
                Err((wait, _)) => return Verdict::Wait(wait),
            }
        }
        // No commit can be read: the headers have to place this one.
        match self.against_lock(qc.view, qc.block_hash) {
            Verdict::Allow if !self.on_stored_chain(qc.block_hash) => Verdict::Wait(W::MissingLink),
            verdict => verdict,
        }
    }

    /// Whether the headers lead from `commit`, whose own is here, down to the lowest block
    /// that the execution store's chain names too; to genesis while that store is empty.
    /// Asked while no commit can be read.
    fn on_stored_chain(&self, commit: B256) -> bool {
        use n42_consensus::committed_head::Wait as W;
        if self.marker() != Marker::Unavailable || self.height_of(commit).is_none() {
            return self.marker() != Marker::Unavailable;
        }
        let lowest = |block: B256| match self.height_of(block) {
            None => Some(block),
            Some(height) => match self.descend(block, height, 0, None) {
                Ok(end) | Err((W::MissingLink, end)) => Some(end),
                Err(_) => None,
            },
        };
        let store = self.store_head.as_ref().and_then(|head| head());
        let base = match (store.filter(|(height, _)| *height > 0), &self.reseed) {
            (Some((_, head)), _) => lowest(head),
            (None, Some((identity, _))) => Some(identity.genesis_hash),
            (None, None) => lowest(commit),
        };
        base.is_some() && lowest(commit) == base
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
        self.note_certified(qc);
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
                && known.is_none_or(|(view, hash)| {
                    qc.view > view || qc.view == view && qc.block_hash != hash
                })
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
    /// names is here. C, the known commit, a waiting one and one decided before cost
    /// nothing. One below the known commit's view is looked for on that one's chain
    /// first ([`Self::check_lower`]).
    fn offer_carried(&self, block: B256) {
        let Some((identity, set)) = &self.reseed else {
            return;
        };
        let Some(qc) = self.links.embedded_qc(block) else {
            return;
        };
        let carried = (qc.view, qc.block_hash);
        let head = match self.marker() {
            Marker::Committed { hash, view } => Some((view, hash)),
            _ => None,
        };
        let known = self.known_commit();
        let lock = locked(&self.lock)
            .as_ref()
            .map(|lock| (lock.view, lock.block_hash));
        let waiting = self.commit_in_view(qc.view).map(|block| (qc.view, block));
        if head == Some(carried)
            || waiting == Some(carried)
            || locked(&self.settled).contains(&carried)
            || locked(&self.carried_on).is_some_and(|(_, last)| last == qc.block_hash)
            || locked(&self.below)
                .iter()
                .any(|check| (check.qc.view, check.qc.block_hash) == carried)
        {
            return;
        }
        let second = |held: Option<(u64, B256)>| {
            held.is_some_and(|(view, block)| view == qc.view && block != qc.block_hash)
        };
        let lower = known.as_ref().is_some_and(|known| qc.view < known.view)
            && !(second(head) || second(lock) || second(waiting));
        if let Some(known) = known.as_ref().filter(|_| lower) {
            if let Ok(qc) = n42_network::quorum_certificate_from_h2(qc) {
                self.check_lower(qc, known);
            }
            return;
        }
        let Ok(qc) = verified_embedded(qc, *identity, set) else {
            return;
        };
        match known {
            Some(known) if known.view == qc.view => self.note_fork(&known, &qc),
            _ => self.offer_commit(&qc),
        }
    }

    /// Places a commit below the known one against it, and against C while the known
    /// one's header is missing: with the start's lower sources, so it holds no vote and
    /// never becomes C. Its signature is checked only when it is on another chain.
    fn check_lower(&self, qc: QuorumCertificate, known: &QuorumCertificate) {
        self.place_lower(&qc, known.block_hash);
        if self.height_of(known.block_hash).is_none()
            && let Marker::Committed { hash, .. } = self.marker()
            && hash != known.block_hash
        {
            let on_c = locked(&self.carried_on)
                .filter(|(head, _)| *head == hash)
                .is_some_and(|(_, last)| self.stands_on(qc.block_hash, last));
            if on_c || self.stands_on(qc.block_hash, hash) {
                *locked(&self.carried_on) = Some((hash, qc.block_hash));
            } else {
                self.place_lower(&qc, hash);
            }
        }
        self.check_below(true);
    }

    /// Whether `target` is `block` or one of the next [`CARRIED_KEPT`] below it.
    fn stands_on(&self, block: B256, target: B256) -> bool {
        let mut at = Some(block);
        for _ in 0..=CARRIED_KEPT {
            match at {
                Some(hash) if hash == target => return true,
                Some(hash) => at = self.links.link(hash).map(|link| link.parent),
                None => return false,
            }
        }
        false
    }

    /// One that `qc` stands on is decided with it, from where its walk stopped.
    fn place_lower(&self, qc: &QuorumCertificate, head: B256) {
        let mut below = locked(&self.below);
        let mut stopped_at = Some(std::time::Instant::now());
        let mut cursor = None;
        let top = self.height_of(head);
        let below_top = |block| top.is_some() && self.height_of(block) <= top;
        below.retain(|check| {
            let with_it = check.unverified
                && check.head == Some(head)
                && check.qc.view < qc.view
                && self.stands_on(qc.block_hash, check.qc.block_hash);
            if with_it {
                stopped_at = check.stopped_at;
                cursor = check
                    .cursor
                    .filter(|_| below_top(check.qc.block_hash) && below_top(qc.block_hash));
            }
            !with_it
        });
        if below.iter().filter(|check| check.unverified).count() >= CARRIED_KEPT
            && let Some(at) = below.iter().position(|check| check.unverified)
        {
            let lost = below.remove(at);
            tracing::error!(
                target: "n42::cl::committed_head",
                view = lost.qc.view,
                block_hash = %lost.qc.block_hash,
                "lower commits at their bound: this one is no longer compared (ruling 60)"
            );
        }
        below.push(BelowCheck {
            source: SeedSource::EmbeddedHeaderQc,
            qc: qc.clone(),
            unverified: true,
            head: Some(head),
            cursor,
            headers: 0,
            waiting: true,
            stopped_at,
            by_record: false,
            head_view: None,
            over: None,
        });
    }

    /// What a file that the start could not read holds, read later: each certificate that
    /// verifies is offered as a commit that was just seen.
    fn take_waiting(&self, commits: &[QuorumCertificate]) {
        for qc in commits {
            if self.embedded_holds(qc) {
                self.offer_commit(qc);
            } else {
                tracing::warn!(
                    target: "n42::cl::committed_head",
                    view = qc.view,
                    block_hash = %qc.block_hash,
                    "a certificate in the file of the waiting commits does not verify: left out"
                );
            }
        }
    }

    fn embedded_holds(&self, qc: &QuorumCertificate) -> bool {
        self.reseed.as_ref().is_some_and(|(identity, set)| {
            #[cfg(test)]
            EMBEDDED_CHECKS.with(|checks| checks.set(checks.get() + 1));
            let profile = ConsensusSigningProfile::H2V4(*identity);
            verify_commit_qc_with_profile(qc, set, &B256::ZERO, profile).is_ok()
        })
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

    /// Whether `block` stands above C's height. Without C's header: whether its own is
    /// here, as only a commit whose headers lead down to C gets here then.
    fn above_c(&self, block: B256) -> bool {
        let Marker::Committed { hash, .. } = self.marker() else {
            return false;
        };
        match (self.links.link(block), self.links.link(hash)) {
            (Some(block), Some(head)) => block.height > head.height,
            (Some(_), None) => true,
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
            // C's header is missing, and a child on the way down from the commit names it.
            Marker::Committed { hash, view }
                if qc.view > view && qc.block_hash != hash && self.height_of(hash).is_none() =>
            {
                use n42_consensus::committed_head::{Refuse as R, Wait as W};
                let Some(height) = self.height_of(qc.block_hash) else {
                    return Verdict::Wait(W::HeadUnknown);
                };
                match self.descend(qc.block_hash, height, 0, Some(hash)) {
                    Ok(reached) if reached == hash => Verdict::Allow,
                    Ok(_) => Verdict::Refuse(R::ConflictsWithHead),
                    Err((W::WalkTooLong, _)) => Verdict::Wait(W::WalkTooLong),
                    Err(_) => Verdict::Wait(W::HeadUnknown),
                }
            }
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

    /// The view of the certificate that names `block` as C or as the known commit.
    fn view_of(&self, block: B256) -> Option<u64> {
        match self.marker() {
            Marker::Committed { hash, view } if hash == block => Some(view),
            _ => self
                .known_commit()
                .filter(|known| known.block_hash == block)
                .map(|known| known.view),
        }
    }

    /// Whether `qc`, a commit of a lower view than the committed block `head`'s whose
    /// header is missing, is on `head`'s chain. Views are those of the certificates: a
    /// block proposed again has a header of a lower view than its certificate. Of two
    /// commits the one of the higher view stands on the other, so `qc`'s block is between
    /// `head` and any commit of a lower view below it, or genesis: with every header on
    /// that way here and its hash not among them, it is on another chain. `None` while a
    /// header is missing or the walk is not done. `base` is known to be a commit of a
    /// lower view. One that stands above `head` counts as beside it: no quorum commits a
    /// block again below a later commit.
    fn is_among(
        &self,
        head: B256,
        qc: &QuorumCertificate,
        base: Option<B256>,
        over: &mut Option<OverView>,
        budget: &mut u64,
    ) -> Option<bool> {
        let mut at = match *over {
            Some(at) => at,
            None => OverView {
                block: head,
                height: self.height_of(head)?,
                lower: None,
            },
        };
        let lower: Vec<B256> = locked(&self.settled)
            .iter()
            .filter(|(view, _)| *view < qc.view)
            .map(|(_, block)| *block)
            .chain(base)
            .collect();
        let mut checks = OVER_CHECKS;
        let end = loop {
            if at.block == qc.block_hash {
                break Some(true);
            }
            if at.height == 0 || at.lower == Some(at.block) || lower.contains(&at.block) {
                break Some(false);
            }
            if *budget == 0 || checks == 0 {
                break None;
            }
            let Some(link) = (self.links.link(at.block)).filter(|link| link.height == at.height)
            else {
                break None;
            };
            if at.lower.is_none()
                && let Some((identity, set)) = &self.reseed
                && let Some(carried) = self.links.embedded_qc(at.block)
                && carried.view < qc.view
            {
                checks -= 1;
                at.lower = verified_embedded(carried, *identity, set)
                    .ok()
                    .map(|qc| qc.block_hash);
            }
            at.block = link.parent;
            at.height -= 1;
            *budget -= 1;
        };
        *over = Some(at);
        end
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
        let mut placed = Vec::new();
        locked(&self.below).retain_mut(|check| {
            if waiting_only && !check.waiting {
                return true;
            }
            let head = match (check.head, self.marker()) {
                (Some(head), _) => head,
                (None, Marker::Committed { hash, .. }) => *check.head.insert(hash),
                _ => return true,
            };
            check.head_view = check.head_view.or_else(|| self.view_of(head));
            let mut own = WALK_BUDGET;
            let budget = if check.waiting { &mut own } else { &mut shared };
            let before = *budget;
            let height = self
                .anchor_height
                .filter(|_| check.source == SeedSource::Cp1Anchor);
            let bare = self.links.link(check.qc.block_hash).is_none();
            let mut result = if bare && check.by_record {
                Verdict::Wait(W::MissingLink)
            } else {
                self.relation_to(head, &check.qc, height, &mut check.cursor, budget)
            };
            // The record's height is no proof: only the headers are one.
            let by_record = bare && matches!(result, Verdict::Refuse(_));
            if by_record {
                result = Verdict::Wait(W::MissingLink);
            }
            if bare
                && result == Verdict::Wait(W::MissingLink)
                && check.head_view.is_some_and(|view| check.qc.view < view)
            {
                result = match self.is_among(head, &check.qc, None, &mut check.over, budget) {
                    Some(true) => Verdict::Allow,
                    Some(false) => {
                        Verdict::Refuse(n42_consensus::committed_head::Refuse::NotAncestorOfHead)
                    }
                    // Under way: the walk goes on at the next look.
                    None if check.over.is_some_and(|over| {
                        (self.links.link(over.block)).is_some_and(|link| link.height == over.height)
                    }) =>
                    {
                        Verdict::Wait(W::WalkTooLong)
                    }
                    None => result,
                };
            }
            check.headers += before - *budget;
            if by_record && matches!(result, Verdict::Wait(_)) {
                check.by_record = true;
                tracing::error!(
                    target: "n42::cl::committed_head",
                    view = check.qc.view,
                    block_hash = %check.qc.block_hash,
                    recorded_height = ?height,
                    "another block is at the height the CP1 anchor record names: the anchor's \
                     header is asked for, or the headers below that height decide (ruling 60)"
                );
            }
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
                        "check of a lower commit stopped: it goes on when the header is here"
                    );
                }
                return true;
            }
            if check.unverified && result != Verdict::Allow && !self.embedded_holds(&check.qc) {
                return false;
            }
            tracing::info!(
                target: "n42::cl::committed_head",
                source = check.source.label(),
                view = check.qc.view,
                block_hash = %check.qc.block_hash,
                headers = check.headers,
                result = if result == Verdict::Allow { "same_chain" } else { "other_chain" },
                "check of a lower commit done"
            );
            ended.push((check.source, check.headers, result));
            if result == Verdict::Allow && check.unverified {
                *locked(&self.carried_on) = Some((head, check.qc.block_hash));
            } else if result == Verdict::Allow && !self.above_c(check.qc.block_hash) {
                placed.push((check.qc.view, check.qc.block_hash));
            }
            if result != Verdict::Allow {
                conflict = Some((head, check.qc.clone(), result.label()));
            }
            false
        });
        for (view, block) in placed {
            self.note_settled(view, block);
        }
        if let Some((head, qc, reason)) = conflict {
            match self.known_commit().filter(|known| known.block_hash == head) {
                Some(known) => self.record_conflict(head, known.view, &qc, reason),
                None => self.record_divergence(&qc, reason),
            }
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

    /// The start's verified sources other than C. One below C holds no vote: each is
    /// placed against C [`WALK_BUDGET`] headers at a time, now and with the
    /// re-decides, and records the divergence when it is on another chain. A
    /// first turn that finds a header missing is taken again before every
    /// verdict. With no C yet they wait for the first one. One above C waits as
    /// any verified commit does, and is named at once. Another block in C's view is the
    /// fork.
    pub fn with_seed_sources(self, sources: Vec<(SeedSource, QuorumCertificate)>) -> Self {
        sources.iter().for_each(|(_, qc)| self.note_certified(qc));
        let (above, below): (Vec<_>, Vec<_>) = sources.into_iter().partition(|(_, qc)| match self
            .marker()
        {
            Marker::Committed { view, .. } => qc.view > view,
            marker => matches!(marker, Marker::Genesis { .. } | Marker::Unavailable),
        });
        let c = self.marker();
        if let Marker::Committed { hash, view } = c
            && let Some((_, qc)) =
                (below.iter()).find(|(_, qc)| qc.view == view && qc.block_hash != hash)
        {
            self.record_divergence(qc, "two_blocks_in_one_view");
        }
        for (_, qc) in above {
            self.note_known(&qc);
            self.hold_pending(&qc, Some("known_at_the_start"), None);
        }
        // A fork among them is found here; what is placed is handed back again.
        let _ = self.redecide_pending();
        *locked(&self.redecided_at) = None;
        *locked(&self.below) = below
            .into_iter()
            .map(|(source, qc)| BelowCheck {
                source,
                qc,
                unverified: false,
                head: None,
                cursor: None,
                headers: 0,
                waiting: true,
                stopped_at: None,
                by_record: false,
                head_view: None,
                over: None,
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

    /// [`Seed::untold`]: given to the engine once, which commits it when it is above
    /// the last commit.
    pub fn with_untold_commit(self, commit: Option<QuorumCertificate>) -> Self {
        *locked(&self.placed) = commit;
        self
    }

    #[cfg(test)]
    pub(crate) fn carried_out(&self) -> Option<(u64, B256)> {
        *locked(&self.carried_out)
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
        self.retry_flag();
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
        self.retry_flag();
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
    ///   A start that finds the flag or the evidence file comes up Diverged
    ///   (delta review B).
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
                if self.diverged() {
                    return CommitAdmission::Conflict;
                }
                let placed = self.pending_map().get(&qc.view).is_some_and(|entry| {
                    entry.qc.block_hash == qc.block_hash && entry.extends == Some(B256::ZERO)
                });
                if placed {
                    return CommitAdmission::Extends;
                }
                return match self.first_place(qc) {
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
                if !self.stands_beside(qc, c_view) {
                    return CommitAdmission::Extends;
                }
                self.hold_pending(qc, Some("another_commit_waits"), None);
                self.stands_beside(qc, c_view);
                self.after_hold()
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
        self.retry_flag();
        self.look_at_headers();
        self.tell_lock_not_above();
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
        self.compare_certified(None);
        self.check_below(false);
        if nothing_pending {
            return Vec::new();
        }
        let entries: Vec<PendingCommit> = self.pending_map().values().cloned().collect();
        let mut ready = Vec::new();
        let mut shared = WALK_BUDGET;
        // The highest one holds the votes: a turn of its own.
        let mut own = WALK_BUDGET;
        let highest = entries.last().map(|entry| entry.qc.view);
        for entry in entries {
            let (qc, mut cursor, base) = (entry.qc, entry.cursor, entry.base);
            let budget = if highest == Some(qc.view) {
                &mut own
            } else {
                &mut shared
            };
            let c_view = match self.marker() {
                Marker::Committed { view, .. } => view,
                Marker::Diverged { .. } => break,
                Marker::Genesis { .. } | Marker::Unavailable => {
                    let verdict = self.first_place(&qc);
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
                Verdict::Allow if self.stands_beside(&qc, c_view) => {}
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
                    // As it is now: one placed in this turn may have ended the search.
                    let mut over = (self.pending_map().get(&qc.view)).and_then(|entry| entry.over);
                    let among = match self.marker() {
                        Marker::Committed { hash, .. } if qc.view < c_view => {
                            self.is_among(hash, &qc, base, &mut over, budget)
                        }
                        _ => None,
                    };
                    match among {
                        Some(true) => self.settle_pending(&qc),
                        Some(false) => {
                            self.record_divergence(&qc, "other_chain");
                            let mut pending = self.pending_map();
                            pending.remove(&qc.view);
                            self.set_pending_gauge(&pending);
                            break;
                        }
                        None => {
                            if let Some(entry) = self.pending_map().get_mut(&qc.view) {
                                entry.over = over;
                            }
                        }
                    }
                }
                // Certified before C it holds nothing, also when it is higher than C.
                Verdict::Wait(_) => {}
            }
        }
        self.tell_waiting(&ready);
        ready
    }

    fn take_placed(&self) -> Option<QuorumCertificate> {
        locked(&self.placed).take()
    }

    fn compares_sources(&self) -> bool {
        locked(&self.below).iter().any(|check| !check.unverified)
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
            Marker::Committed { hash, .. } if hash == qc.block_hash => {
                return self.note_known(qc);
            }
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

    fn committed_qc(&self) -> Option<QuorumCertificate> {
        let Marker::Committed { hash, view } = self.marker() else {
            return None;
        };
        let all = locked(&self.certified);
        let at = all.get(&hash)?;
        [&at.low, &at.high]
            .into_iter()
            .find(|qc| qc.view == view)
            .cloned()
    }

    /// After a found fork the file stays as it is. A failed write holds no vote; it is
    /// tried again.
    fn keep_waiting(&self) {
        let Some(flag) = self.divergence_flag.as_deref() else {
            return;
        };
        if self.diverged() {
            return;
        }
        let waiting = self.waiting_now();
        let names: Vec<_> = waiting.iter().map(|qc| (qc.view, qc.block_hash)).collect();
        let path = crate::waiting_commits::waiting_commits_path(flag);
        let mut on_disk = locked(&self.waiting_on_disk);
        // An unread file stays in its place while there is nothing to write.
        let unread = (self.waiting_unread).load(std::sync::atomic::Ordering::SeqCst);
        if on_disk.is_none() && names.is_empty() && (unread || !path.exists()) {
            *on_disk = Some(Vec::new());
        }
        if on_disk.as_ref() == Some(&names) {
            return;
        }
        let mut failed_at = locked(&self.waiting_failed_at);
        if failed_at.is_some_and(|at| at.elapsed() < FLAG_RETRY_EVERY) {
            return;
        }
        if unread
            && self.reseed.is_some()
            && let Ok(commits) = crate::waiting_commits::load_waiting_commits(&path)
        {
            (self.waiting_unread).store(false, std::sync::atomic::Ordering::SeqCst);
            *on_disk = None;
            drop((on_disk, failed_at));
            self.take_waiting(&commits);
            return self.keep_waiting();
        }
        let moved = if unread {
            crate::waiting_commits::move_unread_aside(&path).inspect(|()| {
                (self.waiting_unread).store(false, std::sync::atomic::Ordering::SeqCst);
            })
        } else {
            Ok(())
        };
        match moved.and_then(|()| {
            crate::waiting_commits::write_waiting_commits(&path, &waiting)?;
            crate::qualification_abort_at("waiting_commits_persisted");
            Ok(())
        }) {
            Ok(()) => (*on_disk, *failed_at) = (Some(names), None),
            Err(error) => {
                *failed_at = Some(std::time::Instant::now());
                if once_a_minute(&self.waiting_logged_at) {
                    tracing::error!(
                        target: "n42::cl::committed_head",
                        %error,
                        path = %path.display(),
                        waiting = names.len(),
                        "could not write the file of the waiting commits (waiting_commits.bin), tried again: do not \
                         restart this node, a restart may not know them"
                    );
                }
            }
        }
    }

    fn note_carried_out(&self, qc: &QuorumCertificate) {
        *locked(&self.carried_out) = Some((qc.view, qc.block_hash));
    }

    fn on_committed_chain(&self, block: B256) -> Option<bool> {
        let head = match self.marker() {
            Marker::Diverged { .. } => return Some(false),
            Marker::Genesis { .. } | Marker::Unavailable => return Some(true),
            Marker::Committed { hash, .. } => hash,
        };
        if block == head {
            return Some(true);
        }
        let beside: Vec<_> = self
            .pending_map()
            .values()
            .filter(|entry| entry.beside)
            .map(|entry| entry.qc.block_hash)
            .collect();
        if beside
            .into_iter()
            .any(|commit| self.met_on_the_way(block, None, commit) != Ok(false))
        {
            return None;
        }
        let (at, top) = (self.height_of(block)?, self.height_of(head)?);
        let (from, start, target, want) = if at >= top {
            (block, at, top, head)
        } else {
            (head, top, at, block)
        };
        // A walk past its budget goes on at the next question.
        let reached = self.descend(from, start, target, Some(want)).ok()?;
        Some(reached == want)
    }

    fn committed_below(&self, block: B256, head: B256) -> bool {
        let lower = |low, high| matches!((self.height_of(low), self.height_of(high)), (Some(low), Some(high)) if low < high);
        lower(block, head)
            && self.committed_head_reaches(head) == Some(true)
            && self.on_committed_chain(head) == Some(true)
            && self.on_committed_chain(block) == Some(true)
    }

    fn note_execution_head(&self, block: B256) {
        *locked(&self.execution_head) = Some(block);
    }

    fn committed_block(&self) -> Option<(B256, u64)> {
        let Marker::Committed { hash, .. } = self.marker() else {
            return None;
        };
        Some((hash, self.height_of(hash)?))
    }

    fn committed_head_reaches(&self, block: B256) -> Option<bool> {
        let hash = match self.marker() {
            Marker::Committed { hash, .. } => hash,
            // A commit is known and has no place yet, or none can be read: the head does
            // not go ahead of it.
            Marker::Genesis { .. } if !self.pending_map().is_empty() => return Some(false),
            Marker::Unavailable => return Some(false),
            _ => return None,
        };
        let (at, top) = (self.height_of(block), self.height_of(hash));
        Some(block == hash || at.is_some() && at <= top)
    }

    fn known_commit(&self) -> Option<QuorumCertificate> {
        locked(&self.known).clone()
    }

    fn note_fork(&self, held: &QuorumCertificate, other: &QuorumCertificate) {
        self.record_two_in_one_view(held, other);
    }

    fn divergence_durable(&self) -> bool {
        self.write_flag_if_unwritten()
    }

    fn diverged(&self) -> bool {
        matches!(self.marker(), Marker::Diverged { .. })
    }

    fn decide_now(&self) {
        *locked(&self.redecided_at) = None;
    }

    fn pending_commits(&self) -> usize {
        self.pending_map().len()
    }

    fn commit_waits_for(&self, block: B256) -> bool {
        (self.pending_map().values()).any(|entry| entry.qc.block_hash == block)
    }

    fn commits_held(&self) -> u64 {
        self.held.load(std::sync::atomic::Ordering::Relaxed)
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
            old => {
                if let Marker::Committed { hash, view } = old {
                    self.note_settled(view, hash);
                }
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
        if let Some((_, highest)) = pending.range_mut(view + 1..).next_back() {
            highest.kept = true;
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

    fn note_header_below(&self) {
        if !locked(&self.below).is_empty() {
            self.check_below(true);
        }
    }

    fn note_header(&self, hash: B256) {
        if self.links.link(hash).is_some()
            && !matches!(self.marker(), Marker::Genesis { .. } | Marker::Unavailable)
        {
            self.offer_carried(hash);
            self.check_below(true);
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
            let missing = self.links.link(at).is_none().then_some((at, 0));
            if missing.is_some() {
                self.say_missing(at, 0);
            }
            // A waiting commit may end the wait before that header does.
            let mut waiting = self.waiting_links();
            if let (Some((_, hash)), Some(walk)) = (self.unplaced(), gap)
                && self.height_of(hash).is_some()
            {
                waiting.extend(self.gap(hash, walk.height, None).map(|gap| (gap, 0)));
            }
            return self.in_turn(&waiting).or(missing);
        }
        let floor = match self.marker() {
            Marker::Genesis { .. } => Some(0),
            Marker::Committed { hash, view } => match self.links.link(hash) {
                Some(link) => Some(link.height),
                None => {
                    self.say_missing(hash, view);
                    // The way down from the highest waiting commit may decide as well.
                    let mut others = self.waiting_links();
                    if let Some((_, commit)) = self.unplaced()
                        && self.height_of(commit).is_some()
                    {
                        others.extend(self.gap(commit, 0, Some(hash)).map(|gap| (gap, 0)));
                    }
                    return self.in_turn(&others).or(Some((hash, view)));
                }
            },
            Marker::Unavailable => None,
            Marker::Diverged { .. } => return None,
        };
        let unplaced = self.unplaced();
        if let Some((view, hash)) = unplaced
            && self.height_of(hash).is_none()
        {
            return Some(self.highest_or_another(hash, view, block, parent, floor));
        }
        if block != B256::ZERO {
            let start = match self.links.link(block) {
                Some(_) => block,
                None => parent.unwrap_or(block),
            };
            let gap = self.gap(start, floor?, None).map(|block| (block, 0));
            return self.in_turn(&self.waiting_links()).or(gap);
        }
        let lock = locked(&self.lock)
            .as_ref()
            .map(|lock| (lock.block_hash, lock.view));
        if let Some((_, hash)) = unplaced {
            let gap = match (floor, lock) {
                (Some(floor), _) => self.gap(hash, floor, None),
                (None, Some((lock, _))) => self
                    .gap(lock, self.height_of(hash).unwrap_or(0), Some(hash))
                    .or_else(|| self.gap(hash, 0, None)),
                (None, None) => self.gap(hash, 0, None),
            };
            if let Some(gap) = gap {
                let view = lock.filter(|(lock, _)| *lock == gap);
                let gap = (gap, view.map_or(0, |(_, view)| view));
                // Either may decide: the gap below the highest or a lower one's header.
                return self.in_turn(&self.waiting_links()).or(Some(gap));
            }
        }
        // The lower ones without a header, or with one missing on their way, in turn.
        let lower = self.waiting_links();
        // Every other turn goes to the start's sources below.
        if let Some(link) = self.in_turn(&lower) {
            return Some(link);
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
/// The evidence of a found fork beside the flag: written first, and enough to halt a start.
pub const FORK_EVIDENCE_FILE: &str = "fork-evidence.json";

fn evidence_file(flag: &std::path::Path) -> std::path::PathBuf {
    flag.with_file_name(FORK_EVIDENCE_FILE)
}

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
    /// The certificate of `head`; empty for genesis and in older files.
    #[serde(default)]
    pub head_qc_bincode_hex: String,
    /// Of two commits of one block around the other's the lower one; empty otherwise.
    #[serde(default)]
    pub low_qc_bincode_hex: String,
}

/// Adds a found fork to the note of the first start.
fn note_fork(path: &std::path::Path, flag: Option<&DivergenceFlag>) -> std::io::Result<()> {
    let what = flag.map_or("found fork: its files cannot be read".to_owned(), |flag| {
        format!(
            "found fork: commit {:#x} of view {} beside {:#x} of view {}",
            flag.commit, flag.commit_view, flag.head, flag.head_view
        )
    });
    path.parent()
        .map_or(Ok(()), |dir| crate::first_start::add_halt(dir, &what))
}

fn flag_tmp(path: &std::path::Path) -> std::path::PathBuf {
    path.with_extension("json.tmp")
}

/// Writes the flag durably (temp file, fsync, rename, directory fsync).
pub fn write_divergence_flag(path: &std::path::Path, flag: &DivergenceFlag) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = flag_tmp(path);
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(flag).map_err(std::io::Error::other)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// The marker a start takes from the evidence file or the flag: `None` without either. One
/// that cannot be parsed still halts (`B256::ZERO` hashes), and so does the temporary file
/// that a stop during the write left: only a found fork begins that write. Evidence that is
/// in the flag only is put into its file. One ERROR line names the files. `Err`: a file could
/// not be read, which says nothing; the caller refuses the start.
#[allow(clippy::type_complexity)]
pub fn load_divergence_flag(
    path: &std::path::Path,
) -> std::io::Result<Option<(Marker, Option<DivergenceFlag>)>> {
    let evidence = evidence_file(path);
    let (mut files, mut flag) = (Vec::new(), None);
    for file in [
        evidence.clone(),
        flag_tmp(&evidence),
        path.to_path_buf(),
        flag_tmp(path),
    ] {
        match std::fs::read(&file) {
            Ok(bytes) => {
                flag = flag.or_else(|| serde_json::from_slice::<DivergenceFlag>(&bytes).ok())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", file.display()),
                ));
            }
        }
        files.push(file);
    }
    if files.is_empty() {
        return Ok(None);
    }
    // An earlier write of the note may have failed.
    if let Err(error) = note_fork(path, flag.as_ref()) {
        tracing::error!(target: "n42::cl::committed_head", %error, "the fork is not in the note of the first start");
    }
    if let Some(flag) = flag.as_ref().filter(|_| !files.contains(&evidence))
        && let Err(error) = write_divergence_flag(&evidence, flag)
    {
        tracing::error!(target: "n42::cl::committed_head", %error, "{FORK_EVIDENCE_UNWRITTEN}");
    }
    tracing::error!(
        target: "n42::cl::committed_head",
        ?files,
        evidence = %evidence.display(),
        recorded = ?flag,
        "{FOUND_FORK}: an earlier run recorded it. This node signs nothing; it goes \
         on receiving and serving. Moving the flag file does not free it: the evidence file \
         halts it too (devlog-283)"
    );
    let (head, commit) = flag
        .as_ref()
        .map_or((B256::ZERO, B256::ZERO), |flag| (flag.head, flag.commit));
    Ok(Some((Marker::Diverged { head, commit }, flag)))
}

/// devlog-283 step 2c: where a seeded C came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedSource {
    Marker,
    SnapshotCommit,
    CommitDomainLock,
    Cp1Anchor,
    EmbeddedHeaderQc,
    WaitingCommit,
}

impl SeedSource {
    pub fn label(self) -> &'static str {
        match self {
            SeedSource::Marker => "marker",
            SeedSource::SnapshotCommit => "snapshot_last_committed_qc",
            SeedSource::CommitDomainLock => "locked_qc_commit_domain",
            SeedSource::Cp1Anchor => "cp1_anchor_qc",
            SeedSource::EmbeddedHeaderQc => "embedded_header_qc",
            SeedSource::WaitingCommit => "waiting_commit",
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

/// How many sources above the base a start walks down from, highest first; the resolver
/// places the others.
const SEED_TRIES: usize = 8;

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
    /// The commits that waited in the last run. None of them becomes C here: each is
    /// placed as any waiting commit.
    pub waiting: Vec<QuorumCertificate>,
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
    /// The commit that the stored chain confirms when there is no marker file: the start
    /// writes it as the marker.
    pub record: Option<QuorumCertificate>,
}

#[cfg(test)]
thread_local! {
    /// Signature checks of headers' CommitQCs on this thread.
    pub(crate) static EMBEDDED_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Seed {
    /// C's certificate for the engine to commit: the node may have stopped between
    /// the marker and the snapshot. Not the CP1 anchor, which the engine adopts as
    /// the lock only.
    pub fn untold(&self, inputs: &SeedInputs) -> Option<QuorumCertificate> {
        let anchor = inputs
            .cp1_anchor
            .as_ref()
            .and_then(|at| at.qc.as_ref().ok());
        let named = |qc: &QuorumCertificate| (qc.view, qc.block_hash);
        self.commit
            .clone()
            .filter(|commit| anchor.map(named) != Some(named(commit)))
    }
}

/// `qc` in its native form, when it verifies as a CommitQC of `validator_set`.
fn verified_embedded(
    qc: n42_network::h2_wire::H2QuorumCertificate,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
) -> Result<QuorumCertificate, String> {
    #[cfg(test)]
    EMBEDDED_CHECKS.with(|checks| checks.set(checks.get() + 1));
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

/// devlog-283 step 2c: C at start, read-only. The marker file is written by the
/// first commit of this run; without one the start writes [`Seed::record`].
///
/// C is the highest candidate whose headers lead down to the marker, or to what stands
/// for it, and below any other without a header, that verifies as a CommitQC: commit domain,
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
    // Ruling 60: the sources are measured against the marker; without one against the
    // highest commit on the stored chain when that chain also has the anchor, or there
    // is none, else against the anchor. C is the highest source whose headers lead down to
    // that one, and below any source without a header, which is compared first, as in a
    // running node. With nothing to measure against the highest source counts. The others
    // go to the resolver.
    let from = |source: SeedSource| verified.iter().find(|(at, _)| *at == source);
    let (marker, anchor) = (from(SeedSource::Marker), from(SeedSource::Cp1Anchor));
    let way_down = |from: Option<B256>| {
        std::iter::successors(from, |block| chain.link(*block).map(|link| link.parent))
            .take(MAX_WALK as usize)
    };
    let confirmed = if marker.is_some() {
        None
    } else {
        // One turn. An anchor further down is the base: the resolver goes on from the
        // commit to it, and the marker is written when that is through.
        let walk: std::collections::HashSet<B256> = way_down(inputs.head).collect();
        verified
            .iter()
            .rev()
            .filter(|(_, qc)| walk.contains(&qc.block_hash))
            .max_by_key(|(_, qc)| qc.view)
            .filter(|_| anchor.is_none_or(|(_, at)| walk.contains(&at.block_hash)))
    };
    let base = marker.or(confirmed).or(anchor);
    let least = base.map_or(0, |(_, qc)| qc.view);
    let here = |qc: &QuorumCertificate| chain.link(qc.block_hash).is_some();
    let mut waiting: Vec<(SeedSource, QuorumCertificate)> = Vec::new();
    for qc in &inputs.waiting {
        match verify_commit_qc_with_profile(qc, validator_set, &B256::ZERO, profile) {
            Ok(()) => waiting.push((SeedSource::WaitingCommit, qc.clone())),
            Err(error) => {
                tracing::warn!(
                    target: "n42::cl::committed_head",
                    view = qc.view,
                    block_hash = %qc.block_hash,
                    %error,
                    "a certificate in the file of the waiting commits does not verify: left out"
                );
                skipped.push((SeedSource::WaitingCommit, error.to_string()));
            }
        }
    }
    let unplaced = (verified.iter().chain(&waiting))
        .filter(|(_, qc)| qc.view >= least && !here(qc))
        .min_by_key(|(_, qc)| qc.view);
    let no_commit_named = unreadable.is_empty()
        && match inputs.head {
            Some(head) => may_stand_on_genesis(chain, head, identity.genesis_hash),
            None => !inputs.chain_has_blocks,
        };
    let on_genesis = no_commit_named && base.is_none() && inputs.snapshot_commit.is_none();
    let bound = unplaced.filter(|_| base.is_some() || on_genesis);
    let highest = || verified.iter().rev().max_by_key(|(_, qc)| qc.view);
    // The sort is stable: of one view the first source counts.
    let mut above: Vec<_> = (verified.iter())
        .filter(|(_, qc)| {
            qc.view >= least && bound.is_none_or(|(_, at)| qc.view < at.view) && here(qc)
        })
        .collect();
    above.sort_by_key(|(_, qc)| std::cmp::Reverse(qc.view));
    let linked = |qc: &QuorumCertificate| {
        base.is_none_or(|(_, base)| way_down(Some(qc.block_hash)).any(|at| at == base.block_hash))
    };
    let nothing_below = base.is_none() && !on_genesis;
    let best = (above.into_iter())
        .take(SEED_TRIES)
        .find(|(_, qc)| linked(qc))
        .or(base)
        .or_else(|| highest().filter(|_| nothing_below));
    if let Some((source, qc)) = best.filter(|(_, qc)| nothing_below && !here(qc)) {
        tracing::error!(
            target: "n42::cl::committed_head",
            source = source.label(),
            view = qc.view,
            missing = %qc.block_hash,
            "no marker, no anchor and no commit on the stored chain: votes and proposals wait \
             for the header of this commit, which is asked for (ruling 60)"
        );
    }
    // With no base, and beside a source that cannot be read or while the commit's header
    // is missing, the resolver places them all.
    let best = best
        .filter(|(_, qc)| base.is_some() || unreadable.is_empty() && here(qc))
        .map(|(source, qc)| (qc.view, qc.block_hash, *source));
    let record = confirmed
        .filter(|_| inputs.marker.is_none())
        .map(|(_, qc)| qc.clone());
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
    let mut others: Vec<(SeedSource, QuorumCertificate)> = verified
        .into_iter()
        .filter(|(source, qc)| {
            best.is_none_or(|(view, block, chosen)| {
                !(*source == chosen && qc.view == view && qc.block_hash == block)
            })
        })
        .collect();
    for (source, qc) in waiting {
        let known = (others.iter().map(|(_, other)| other).chain(&commit))
            .any(|other| (other.view, other.block_hash) == (qc.view, qc.block_hash));
        if !known {
            others.push((source, qc));
        }
    }
    let seed = match best {
        Some((view, hash, source)) => Seed {
            marker: Marker::Committed { hash, view },
            source: Some(source),
            skipped,
            others,
            commit,
            record,
        },
        None if on_genesis => Seed {
            marker: Marker::Genesis {
                hash: identity.genesis_hash,
            },
            source: None,
            skipped,
            others,
            commit,
            record,
        },
        None => Seed {
            marker: Marker::Unavailable,
            source: None,
            skipped,
            others,
            commit,
            record,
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
    /// (its block's links missing) is held pending: C does not move, every block
    /// waits, one on the commit too, and when the missing header arrives the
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
                Verdict::Wait(Wait::MissingLink),
                "a gap above C"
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

    /// A start source above the marker without a header is compared before the one above
    /// it: no vote before, and on another chain the divergence.
    #[test]
    fn an_unplaced_start_source_above_the_marker_holds_what_is_above_it() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(20, main[20]))),
            snapshot_commit: Some(commit_qc(25, main[25])),
            lock: Some(commit_qc(24, B256::repeat_byte(0x24))),
            head: Some(main[25]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!(got.marker, at(&main, 20), "the marker is C");
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_seed_sources(got.others);
        // The higher one's way down to the marker is here, and the other not on it.
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        let diverged = Verdict::Refuse(Refuse::Diverged);
        assert_eq!(resolver.verdict(main[26], None), diverged);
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
    /// highest: what is held stays held.
    #[test]
    fn a_full_list_keeps_the_lowest_and_the_highest() {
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
        assert_eq!(
            resolver.verdict(main[19], None),
            Verdict::Wait(Wait::MissingLink)
        );
        assert_eq!(resolver.marker(), at(&main, 10), "never taken as C");
        store.put(main[15], raw.to_vec());
        assert!(resolver.redecide_pending().is_empty());
        assert!(resolver.diverged(), "the lower ones are not on its way");
    }

    /// The highest waiting commit when C moved is never the one that goes, also not
    /// when a higher one comes.
    #[test]
    fn a_full_list_keeps_the_commit_that_c_moved_under() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, at(&main, 10));
        let mut commit = commit_qc(1000, B256::repeat_byte(0x70));
        let known = 1000 + PENDING_COMMITS_MAX as u64;
        for view in (1000..known - 1).chain([known]) {
            commit.view = view;
            resolver.offer_commit(&commit);
        }
        resolver.advance(main[11], 20);
        for view in [known - 1, known + 1, known + 2] {
            commit.view = view;
            resolver.offer_commit(&commit);
            assert_eq!(resolver.pending_commits(), PENDING_COMMITS_MAX);
            assert!(resolver.pending_map().contains_key(&known), "{view}");
        }

        // Nor when every other one holds the votes.
        resolver.pending_map().retain(|view, _| *view <= known);
        for view in 500.. {
            if resolver.pending_commits() == PENDING_COMMITS_MAX {
                break;
            }
            commit.view = view;
            resolver.offer_commit(&commit);
        }
        for (view, entry) in resolver.pending_map().iter_mut() {
            entry.suspect = *view != known;
        }
        commit.view = known + 1;
        resolver.offer_commit(&commit);
        assert_eq!(resolver.pending_commits(), PENDING_COMMITS_MAX);
        assert!(resolver.pending_map().contains_key(&known));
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

    /// The lock's chain gets no vote past a waiting commit, the lock above its view or
    /// not, a link down to C missing or not.
    #[test]
    fn a_lock_in_a_waiting_commits_view_lets_no_vote_past_it() {
        for (view, link_missing) in [(15, true), (16, true), (16, false)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 20, 1);
            if link_missing {
                store.remove(&main[12]);
            }
            let resolver = resolver(store.clone(), at(&main, 10));
            resolver.offer_commit(&commit_qc(15, B256::repeat_byte(0x71)));
            // Put there past `note_lock`, which gives the alarm.
            *locked(&resolver.lock) = Some(vote_domain_qc(view, main[15]));
            assert_ne!(resolver.verdict(main[16], None), Verdict::Allow);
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
            let looked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (count, headers) = (looked.clone(), store.clone());
            let links = HashBoundLinks::new(move |hash: &B256| {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                headers.0.lock().unwrap().get(hash).cloned()
            });
            let resolver = MarkerResolver::new(at(&main, 5), links);
            resolver.offer_commit(&commit_qc(1000, commit));
            resolver.note_lock(&vote_domain_qc(top as u64, main[top]));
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
    /// that gets no vote. A certificate of a higher view for a block below it is the fork.
    /// Its header known, and missing.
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
                let beside = view > 200;
                let expected = if beside {
                    CommitAdmission::Conflict
                } else {
                    CommitAdmission::Extends
                };
                assert_eq!(
                    resolver.admit_commit(&commit_qc(view, main[height])),
                    expected
                );
                if beside {
                    // Its way down to C is through and the waiting one is not on it, or
                    // stands higher.
                    assert!(resolver.diverged());
                    break;
                }
                resolver.advance(main[height], view);
                assert!(resolver.redecide_pending().is_empty());
                assert_eq!(resolver.pending(), vec![(200, main[200])], "{height}");
            }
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
    /// the alarm, with its header or without. Votes wait until then.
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
            if !header_known {
                store.remove(&x).unwrap();
            }
            let resolver = resolver(store.clone(), at(&main, 1));
            let (low, high) = (commit_qc(200, x), commit_qc(210, main[210]));
            for commit in [&low, &high] {
                assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
            }
            // The gap is above C: its place is not known yet.
            assert_ne!(resolver.verdict(main[211], None), Verdict::Allow);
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
            assert_eq!(go, Verdict::Refuse(Refuse::Diverged));
            assert!(resolver.diverged());
        }
    }

    /// Commit K of view 18 has no header here; the lock is a Round-1 certificate of view 25
    /// and a link between them is missing: the vote waits. With the links here K is on
    /// that way, or it is not; the vote waits on for K's own header, which lets it go or
    /// gives the alarm. A Round-1 certificate alone gives none.
    #[test]
    fn a_gap_between_the_lock_and_a_waiting_commit_holds_the_vote() {
        for on_the_way in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let fork = build(&store, 30, 2);
            let k = if on_the_way { main[18] } else { fork[18] };
            let own = store.remove(&k).unwrap();
            let gap = store.remove(&main[22]).unwrap();
            let resolver = resolver(store.clone(), at(&main, 10));
            resolver.offer_commit(&commit_qc(18, k));
            resolver.note_lock(&vote_domain_qc(25, main[25]));
            assert!(resolver.redecide_pending().is_empty());
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
            assert_ne!(resolver.child_verdict(main[25]), Verdict::Allow);
            let asked: Vec<_> = (0..16)
                .filter_map(|_| resolver.missing_link(B256::ZERO, None))
                .collect();
            assert!(asked.contains(&(k, 18)), "{asked:?}");
            assert_eq!(
                resolver
                    .missing_link(main[26], None)
                    .map(|(block, _)| block),
                Some(main[22])
            );
            store.put(main[22], gap.to_vec());
            assert!(resolver.redecide_pending().is_empty());
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
            assert!(!resolver.diverged());
            store.put(k, own.to_vec());
            take_ready(&resolver);
            assert_eq!(resolver.diverged(), !on_the_way);
            let verdict = resolver.verdict(main[26], None);
            assert_eq!(verdict == Verdict::Allow, on_the_way, "{verdict:?}");
        }
    }

    /// No marker: commit K of view 18 has no header here, commit X of view 25 leads down to
    /// genesis, or to the imported chain's anchor, with one link missing: nothing moves
    /// and no vote goes. With that link here K is on the way and its own header lets the
    /// vote go, or it is the fork.
    #[test]
    fn a_start_without_a_marker_places_commits_on_genesis_or_the_anchor() {
        for (imported, on_the_way) in [(false, true), (false, false), (true, true), (true, false)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let fork = build(&store, 30, 2);
            let k = if on_the_way { main[18] } else { fork[18] };
            let own = store.remove(&k).unwrap();
            let gap = store.remove(&main[22]).unwrap();
            let inputs = SeedInputs {
                cp1_anchor: imported.then(|| commit_qc(12, main[12]).into()),
                head: imported.then_some(main[12]),
                chain_has_blocks: imported,
                ..Default::default()
            };
            let got = seed(&inputs, &seed_chain(store.clone()));
            let start = if imported { at(&main, 12) } else { genesis() };
            assert_eq!(got.marker, start);
            let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                .with_reseed(identity(), set())
                .with_seed_sources(got.others);
            for commit in [commit_qc(18, k), commit_qc(25, main[25])] {
                assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
            }
            assert!(resolver.redecide_pending().is_empty());
            assert_eq!(resolver.marker(), start);
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
            store.put(main[22], gap.to_vec());
            take_ready(&resolver);
            assert_eq!(resolver.diverged(), !on_the_way, "imported: {imported}");
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
            if on_the_way {
                store.put(k, own.to_vec());
                take_ready(&resolver);
                assert_eq!(resolver.marker(), at(&main, 25));
                assert_eq!(resolver.verdict(main[26], None), Verdict::Allow);
            }
        }
    }

    /// Links by hash, for certificates whose blocks are no real headers.
    struct Rows(HashMap<B256, Link>);

    impl ChainView for Rows {
        fn link(&self, block: B256) -> Option<Link> {
            self.0.get(&block).copied()
        }
    }

    impl EmbeddedQcs for Rows {
        fn embedded_qc(&self, _: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate> {
            None
        }
    }

    /// A directory with a vote record, a Round-1 lock of view 41 and a snapshot whose last
    /// commit is of view 40, and no marker file. The stored chain confirms that commit: it
    /// is C and is written as the marker, beside an anchor below it on that chain too. On
    /// another chain than the anchor nothing is written and nothing signed; a commit without
    /// a header here is not C and not written: nothing is signed before it is placed.
    #[test]
    fn a_directory_with_a_lock_and_a_snapshot_gets_its_marker_at_the_start() {
        use crate::persistence as p;
        let snapshot = include_str!("../testdata/start-sources/consensus_state.json");
        let lock = include_str!("../testdata/start-sources/locked_qc.hex");
        let block = |height: u8| B256::repeat_byte(height);
        let rows = |from: u8, to: u8| -> HashMap<B256, Link> {
            (from..=to)
                .map(|at| {
                    let (parent, height) = (block(at - 1), u64::from(at));
                    (block(at), Link { parent, height })
                })
                .collect()
        };
        let elsewhere = Link {
            parent: block(0xee),
            height: 30,
        };
        for (case, anchor, record) in [
            ("alone", None, true),
            ("above the anchor", Some(block(30)), true),
            ("beside the anchor", Some(block(0xf0)), false),
            ("not on the stored chain", None, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("vote_log.bin");
            let state = dir.path().join("consensus_state.json");
            std::fs::write(&state, snapshot).unwrap();
            std::fs::write(
                p::durable_lock_path(&log),
                hex::decode(lock.trim()).unwrap(),
            )
            .unwrap();
            assert_eq!(p::load_committed_head(&log).unwrap(), None);
            let mut links = rows(25, 41);
            links.insert(block(0xf0), elsewhere);
            if case == "not on the stored chain" {
                links.retain(|hash, _| *hash != block(40) && *hash != block(41));
            }
            let head = if links.contains_key(&block(41)) {
                41
            } else {
                39
            };
            let commit = p::load_consensus_state(&state)
                .unwrap()
                .unwrap()
                .last_committed_qc;
            let inputs = || SeedInputs {
                marker: p::load_committed_head(&log).unwrap().map(Ok),
                snapshot_commit: Some(commit.clone()),
                lock: p::load_durable_lock(&log).unwrap(),
                cp1_anchor: anchor.map(|block| commit_qc(30, block).into()),
                waiting: Vec::new(),
                head: Some(block(head)),
                chain_has_blocks: true,
            };
            let got = seed_marker(&inputs(), &Rows(links.clone()), identity(), &set());
            assert_eq!(got.record, record.then(|| commit.clone()), "{case}");
            if let Some(qc) = &got.record {
                p::write_committed_head(&log, qc).unwrap();
            }
            let written = p::load_committed_head(&log).unwrap();
            assert_eq!(written, record.then(|| commit.clone()), "{case}");
            let c = Marker::Committed {
                hash: block(40),
                view: 40,
            };
            let anchored = Marker::Committed {
                hash: block(0xf0),
                view: 30,
            };
            let expected = match case {
                "beside the anchor" => anchored,
                "not on the stored chain" => Marker::Unavailable,
                _ => c,
            };
            assert_eq!(got.marker, expected, "{case}");
            let resolver = MarkerResolver::new(got.marker, Rows(links.clone()))
                .with_reseed(identity(), set())
                .with_seed_sources(got.others);
            let verdict = resolver.verdict(block(0x99), Some(block(head)));
            assert_eq!(verdict == Verdict::Allow, record, "{case}: {verdict:?}");
            assert_eq!(resolver.diverged(), case == "beside the anchor");
            // The next start has it from the file.
            if record {
                let got = seed_marker(&inputs(), &Rows(links), identity(), &set());
                assert_eq!((got.marker, got.record), (c, None));
                assert_eq!(got.source, Some(SeedSource::Marker));
            }
        }
    }

    /// No commit can be read: the head goes nowhere until one is placed.
    #[test]
    fn without_a_readable_commit_no_block_is_reached() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let resolver = resolver(store, Marker::Unavailable);
        assert_eq!(resolver.committed_head_reaches(main[10]), Some(false));
        resolver.offer_commit(&commit_qc(20, main[20]));
        take_ready(&resolver);
        assert_eq!(resolver.marker(), at(&main, 20));
        assert_eq!(resolver.committed_head_reaches(main[20]), Some(true));
        assert_eq!(resolver.committed_head_reaches(main[21]), Some(false));
    }

    /// The marker file cannot be read and no other source verifies. An old commit without a
    /// header, from a peer, does not become C, and the vote waits; both ways out are asked
    /// for. A commit that the headers link to the stored chain is C, and the vote goes.
    #[test]
    fn an_old_commit_does_not_take_the_place_of_an_unreadable_marker() {
        let store = Arc::new(Store::default());
        let main = build(&store, 60, 1);
        for hash in &main[1..40] {
            store.remove(hash).unwrap();
        }
        let gap = store.remove(&main[52]).unwrap();
        let inputs = SeedInputs {
            marker: Some(Err("checksum mismatch".into())),
            head: Some(main[50]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!((got.marker, got.record), (Marker::Unavailable, None));
        let head = main[50];
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_reseed(identity(), set())
            .with_store_head(Box::new(move || Some((50, head))));
        let old = B256::repeat_byte(0x71);
        assert_eq!(
            resolver.admit_commit(&commit_qc(30, old)),
            CommitAdmission::Pending
        );
        take_ready(&resolver);
        assert_eq!(resolver.marker(), Marker::Unavailable);
        assert!(resolver.wants_commit());
        let asked = resolver.missing_link(B256::ZERO, None);
        assert_eq!(asked, Some((old, 30)));

        let live = commit_qc(53, main[53]);
        assert_eq!(resolver.admit_commit(&live), CommitAdmission::Pending);
        let asked: Vec<_> = (0..16)
            .filter_map(|_| resolver.missing_link(B256::ZERO, None))
            .collect();
        assert!(asked.contains(&(main[52], 0)) && asked.contains(&(old, 30)));
        assert_ne!(resolver.verdict(main[54], None), Verdict::Allow);
        store.put(main[52], gap.to_vec());
        take_ready(&resolver);
        assert_eq!(resolver.marker(), at(&main, 53));
        assert_eq!(resolver.verdict(main[54], None), Verdict::Allow);
        assert_eq!(resolver.pending(), vec![(30, old)]);
        assert!(!resolver.diverged());
    }

    /// No marker file, the anchor more than one turn below a commit on the stored chain:
    /// the start takes the anchor, votes wait while the walk goes on, and the commit is C
    /// when it is through. A link missing on the way stops it there.
    #[test]
    fn a_far_anchor_is_reached_in_turns_from_a_start_without_a_marker() {
        let store = Arc::new(Store::default());
        let top = 3000;
        let main = build(&store, top as u64 + 1, 1);
        let gap = store.remove(&main[500]).unwrap();
        let inputs = SeedInputs {
            snapshot_commit: Some(commit_qc(top as u64, main[top])),
            cp1_anchor: Some(commit_qc(12, main[12]).into()),
            head: Some(main[top]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        assert_eq!((got.marker, got.record), (at(&main, 12), None));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
            .with_reseed(identity(), set())
            .with_seed_sources(got.others);
        for _ in 0..6 {
            take_ready(&resolver);
            assert_ne!(resolver.verdict(main[top + 1], None), Verdict::Allow);
        }
        assert_eq!(resolver.marker(), at(&main, 12));
        let asked = resolver.missing_link(B256::ZERO, None);
        assert_eq!(asked, Some((main[500], 0)));
        store.put(main[500], gap.to_vec());
        for _ in 0..3 {
            take_ready(&resolver);
        }
        assert_eq!(resolver.marker(), at(&main, top));
        assert_eq!(resolver.verdict(main[top + 1], None), Verdict::Allow);
    }

    /// Headers are missing above and below the higher of two commits; the block stands on
    /// the lock. The vote waits, and what is missing is asked for in turn: a lower
    /// commit's own header too.
    #[test]
    fn a_lower_waiting_commit_holds_a_vote_on_the_lock_too() {
        for lower in [false, true] {
            let store = Arc::new(Store::default());
            let main = build(&store, 40, 1);
            store.remove(&main[25]).unwrap();
            store.remove(&main[32]).unwrap();
            let resolver = resolver(store, at(&main, 10));
            let low = B256::repeat_byte(0x55);
            if lower {
                resolver.offer_commit(&commit_qc(22, low));
            }
            resolver.offer_commit(&commit_qc(30, main[30]));
            resolver.note_lock(&vote_domain_qc(35, main[35]));
            assert_ne!(resolver.verdict(main[36], None), Verdict::Allow);
            let asked: Vec<_> = (0..16)
                .filter_map(|_| resolver.missing_link(B256::ZERO, None))
                .collect();
            assert!(asked.contains(&(main[25], 0)), "{asked:?}");
            assert_eq!(asked.contains(&(low, 22)), lower, "{asked:?}");
        }
    }

    /// Nobody may have the highest waiting commit's header: the other missing ones, on
    /// the held block's way and the lower commit's, are asked for in turn with it, each
    /// of them of each of six peers.
    #[test]
    fn every_missing_header_gets_its_turn() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        store.remove(&main[15]).unwrap();
        let (low, high) = (B256::repeat_byte(0x71), B256::repeat_byte(0x72));
        let resolver = resolver(store, at(&main, 10));
        assert_eq!(resolver.missing_link(main[20], None), Some((main[15], 0)));
        for commit in [commit_qc(21, low), commit_qc(22, high)] {
            assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        }
        for (block, expected) in [
            (main[20], vec![(main[15], 0), (low, 21), (high, 22)]),
            (B256::ZERO, vec![(low, 21), (high, 22)]),
        ] {
            let mut asked = std::collections::BTreeSet::new();
            for turn in 0..90 {
                asked.insert((turn % 6, resolver.missing_link(block, None).unwrap()));
            }
            for peer in 0..6 {
                for link in &expected {
                    assert!(asked.contains(&(peer, *link)), "{peer} {link:?}");
                }
            }
            assert_eq!(asked.len(), 6 * expected.len());
        }
    }

    /// A commit of a lower view than C's that stands higher is the fork by the two headers
    /// alone, with one missing below it.
    #[test]
    fn a_lower_commit_that_stands_higher_is_the_fork() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        let mut fork = main[..=10].to_vec();
        for height in 11..=30 {
            fork.push(put_on(&store, fork[height - 1], height as u64, 9));
        }
        // More blocks than the committed chain has at a higher view.
        store.remove(&fork[29]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 5));
        let (low, high) = (commit_qc(24, fork[30]), commit_qc(25, main[25]));
        assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
        assert_eq!(resolver.admit_commit(&high), CommitAdmission::Conflict);
        assert!(resolver.diverged());
    }

    /// Two commits of lower views than C's, each known with its header missing: the one
    /// that C's chain names is dropped, the other is the fork, both without the header.
    #[test]
    fn a_commit_that_c_moved_past_is_decided_without_its_header() {
        for on_the_chain in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 40, 1);
            let other = B256::repeat_byte(0x71);
            let block = if on_the_chain { main[23] } else { other };
            store.remove(&main[23]).unwrap();
            if !on_the_chain {
                store.put(main[23], encode(main[22], 23, 1));
            }
            let resolver = resolver(store, at(&main, 20));
            let low = commit_qc(24, block);
            assert_eq!(resolver.admit_commit(&low), CommitAdmission::Pending);
            resolver.advance(main[25], 25);
            take_ready(&resolver);
            assert_eq!(resolver.pending(), vec![]);
            assert_eq!(resolver.diverged(), !on_the_chain);
            let verdict = resolver.verdict(main[26], None);
            assert_eq!(verdict == Verdict::Allow, on_the_chain, "{verdict:?}");
        }
    }

    /// A member that joined from a snapshot has no headers below a block, and one old
    /// commit message names a block it does not have. It goes on voting, with the anchor as
    /// C and also without any commit at the start; the old one is kept and asked for.
    #[test]
    fn an_old_commit_silences_no_member_that_joined_from_a_snapshot() {
        for anchored in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 60, 1);
            for hash in &main[1..=if anchored { 39 } else { 40 }] {
                store.remove(hash).unwrap();
            }
            let inputs = SeedInputs {
                cp1_anchor: anchored.then(|| commit_qc(40, main[40]).into()),
                head: Some(main[50]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &seed_chain(store.clone()));
            let start = if anchored { at(&main, 40) } else { genesis() };
            assert_eq!(got.marker, start);
            let head = main[50];
            let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                .with_reseed(identity(), set())
                .with_store_head(Box::new(move || Some((50, head))))
                .with_start(got.commit, inputs.head)
                .with_seed_sources(got.others);
            let old = B256::repeat_byte(0x71);
            resolver.offer_commit(&commit_qc(30, old));
            take_ready(&resolver);
            let verdict = resolver.verdict(main[51], None);
            assert_eq!(verdict == Verdict::Allow, anchored, "{verdict:?}");
            assert_eq!(resolver.wants_commit(), !anchored);
            let live = commit_qc(51, main[51]);
            assert_eq!(resolver.admit_commit(&live), CommitAdmission::Extends);
            resolver.advance(main[51], 51);
            take_ready(&resolver);
            assert_eq!(resolver.verdict(main[52], None), Verdict::Allow);
            assert_eq!(resolver.child_verdict(main[51]), Verdict::Allow);
            assert_eq!(resolver.on_committed_chain(main[50]), Some(true));
            assert_eq!(resolver.pending(), vec![(30, old)]);
            let asked = (0..16).any(|_| resolver.missing_link(B256::ZERO, None) == Some((old, 30)));
            assert!(asked, "anchored: {anchored}");
        }
    }

    /// The same old commit where C's chain is held by linked headers down past its place:
    /// to genesis, to an earlier commit, or to the commit that a header carries. It is the
    /// fork without its header.
    #[test]
    fn an_old_commit_beside_a_linked_chain_is_the_fork_without_its_header() {
        for lower in ["genesis", "an earlier commit", "a carried commit"] {
            let store = Arc::new(Store::default());
            let main = build(&store, 60, 1);
            if lower != "genesis" {
                for hash in &main[1..40] {
                    store.remove(hash).unwrap();
                }
            }
            let mut chain = seed_chain(store);
            let mut start = 50;
            match lower {
                "an earlier commit" => start = 45,
                "a carried commit" => {
                    let carried = h2_commit_qc(44, main[44]);
                    chain.embedded.insert(main[45], carried);
                }
                _ => {}
            }
            let resolver =
                MarkerResolver::new(at(&main, start), chain).with_reseed(identity(), set());
            if start < 50 {
                resolver.advance(main[50], 50);
            }
            resolver.offer_commit(&commit_qc(47, B256::repeat_byte(0x71)));
            take_ready(&resolver);
            assert!(resolver.diverged(), "{lower}");
            let stopped = Verdict::Refuse(Refuse::Diverged);
            assert_eq!(resolver.verdict(main[51], None), stopped);
        }
    }

    /// It stands above C, on its chain, with a lower view than C's own certificate: the fork
    /// by the two headers, with one missing between them.
    #[test]
    fn a_lower_commit_above_c_is_the_fork() {
        let store = Arc::new(Store::default());
        let main = build(&store, 40, 1);
        store.remove(&main[28]).unwrap();
        let resolver = resolver(store, at(&main, 20));
        let c = commit_qc(25, main[25]);
        assert_eq!(resolver.admit_commit(&c), CommitAdmission::Extends);
        resolver.advance(main[25], 25);
        assert!(!resolver.diverged());
        resolver.offer_commit(&commit_qc(24, main[30]));
        assert!(resolver.diverged());
    }

    /// A header of `view`, which the resolver never reads.
    fn put_in_view(store: &Store, parent: B256, number: u64, view: u64) -> B256 {
        let mut extra = b"N42H".to_vec();
        extra.extend_from_slice(&view.to_le_bytes());
        extra.extend([0; 96]);
        let raw = n42_consensus::Gov5NativeHeader::from_header(Header {
            parent_hash: parent,
            number,
            extra_data: extra.into(),
            ..Default::default()
        })
        .encode();
        let hash = keccak256(&raw);
        store.put(hash, raw);
        hash
    }

    /// Block K of header view 12 was proposed again and committed in view 20; its header is
    /// late and the marker, of view 26, stands above it. The header view of K's child is
    /// above K's certificate or below it. K is found by its hash: no halt and no wait, as a
    /// message and as a source of the start.
    #[test]
    fn a_commit_of_a_block_proposed_again_is_found_by_its_hash() {
        for child_view in [21, 15] {
            for at_the_start in [false, true] {
                let store = Arc::new(Store::default());
                let main = build(&store, 10, 1);
                let k = put_in_view(&store, main[10], 11, 12);
                let child = put_in_view(&store, k, 12, child_view);
                let c = put_in_view(&store, child, 13, 26);
                let next = put_in_view(&store, c, 14, 27);
                let raw = store.remove(&k).unwrap();
                let commit = commit_qc(20, k);
                let marker = Marker::Committed { hash: c, view: 26 };
                let mut resolver = resolver(store.clone(), marker);
                if at_the_start {
                    let source = (SeedSource::SnapshotCommit, commit.clone());
                    resolver = resolver.with_seed_sources(vec![source]);
                } else {
                    resolver.offer_commit(&commit);
                }
                for _ in 0..2 {
                    assert_eq!(resolver.verdict(next, None), Verdict::Allow);
                    take_ready(&resolver);
                    assert_eq!(resolver.pending(), vec![], "{child_view}");
                    assert!(locked(&resolver.below).is_empty(), "{child_view}");
                    assert!(!resolver.diverged(), "{child_view}");
                    store.put(k, raw.to_vec());
                }
                assert_eq!(resolver.marker(), marker);
            }
        }
    }

    /// As above, and a header above K carries a Round-1 certificate of K's child, of a lower
    /// view than K's commit. It is no commit, so the walk goes on past the child to K.
    #[test]
    fn a_round_one_certificate_does_not_end_the_search_for_a_commit() {
        let store = Arc::new(Store::default());
        let main = build(&store, 10, 1);
        let k = put_in_view(&store, main[10], 11, 12);
        let child = put_in_view(&store, k, 12, 15);
        let c = put_in_view(&store, child, 13, 26);
        let next = put_in_view(&store, c, 14, 27);
        store.remove(&k).unwrap();
        let mut chain = seed_chain(store);
        let certificate = n42_network::h2_wire::H2QuorumCertificate {
            aggregate_signature: (vote_domain_qc(15, child).aggregate_signature)
                .to_bytes()
                .to_vec(),
            ..h2_commit_qc(15, child)
        };
        chain.embedded.insert(c, certificate);
        let marker = Marker::Committed { hash: c, view: 26 };
        let resolver = MarkerResolver::new(marker, chain).with_reseed(identity(), set());
        resolver.offer_commit(&commit_qc(20, k));
        take_ready(&resolver);
        assert!(!resolver.diverged());
        assert_eq!(resolver.pending(), vec![]);
        assert_eq!(resolver.verdict(next, None), Verdict::Allow);
    }

    /// One block has two commits, of views 11 and 14, and its header is late. In either
    /// order, as messages or as sources of a start, that is no fork and votes go.
    #[test]
    fn two_commits_of_one_block_are_no_fork() {
        for views in [[11, 14], [14, 11]] {
            for at_the_start in [false, true] {
                let store = Arc::new(Store::default());
                let main = build(&store, 13, 1);
                let raw = store.remove(&main[11]).unwrap();
                let [first, second] = views.map(|view| commit_qc(view, main[11]));
                let resolver = if at_the_start {
                    let inputs = SeedInputs {
                        marker: Some(Ok(commit_qc(10, main[10]))),
                        snapshot_commit: Some(first),
                        lock: Some(second),
                        head: Some(main[10]),
                        chain_has_blocks: true,
                        ..Default::default()
                    };
                    let got = seed(&inputs, &seed_chain(store.clone()));
                    assert_eq!(got.marker, at(&main, 10));
                    MarkerResolver::new(got.marker, seed_chain(store.clone()))
                        .with_seed_sources(got.others)
                } else {
                    let resolver = MarkerResolver::new(at(&main, 10), seed_chain(store.clone()));
                    for commit in [&first, &second] {
                        assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
                    }
                    resolver
                };
                take_ready(&resolver);
                assert!(!resolver.diverged(), "{views:?} {at_the_start}");
                store.put(main[11], raw.to_vec());
                take_ready(&resolver);
                assert!(!resolver.diverged(), "{views:?} {at_the_start}");
                assert_eq!(resolver.pending(), vec![]);
                let Marker::Committed { hash, .. } = resolver.marker() else {
                    panic!("no commit is placed");
                };
                assert_eq!(hash, main[11]);
                assert_eq!(resolver.verdict(main[12], None), Verdict::Allow);
            }
        }
    }

    /// A member joined from a snapshot whose last block M has a header of view 15. Commit K
    /// of view 20 has no header here. The only commit source is the CP1 anchor above M,
    /// certified in view 30: K holds nothing. Without the anchor nothing is C, whatever
    /// M's header says, and votes wait; M's own certificate of view 30 ends that. K's
    /// header then shows another chain: halt.
    #[test]
    fn a_snapshots_block_counts_with_a_certificate_only() {
        for anchored in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 49, 1);
            for hash in &main[1..40] {
                store.remove(hash).unwrap();
            }
            let m = put_in_view(&store, main[49], 50, 15);
            let k = put_in_view(&store, main[49], 50, 18);
            let above = put_in_view(&store, m, 51, 16);
            let next = put_in_view(&store, above, 52, 31);
            let raw = store.remove(&k).unwrap();
            let inputs = SeedInputs {
                cp1_anchor: anchored.then(|| commit_qc(30, above).into()),
                head: Some(m),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &seed_chain(store.clone()));
            let start = if anchored {
                Marker::Committed {
                    hash: above,
                    view: 30,
                }
            } else {
                genesis()
            };
            assert_eq!((got.marker, got.record), (start, None));
            let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                .with_reseed(identity(), set())
                .with_store_head(Box::new(move || Some((50, m))))
                .with_start(got.commit, inputs.head)
                .with_seed_sources(got.others);
            resolver.offer_commit(&commit_qc(20, k));
            take_ready(&resolver);
            assert_eq!(resolver.marker(), start);
            let verdict = resolver.verdict(next, None);
            assert_eq!(verdict == Verdict::Allow, anchored, "{verdict:?}");
            assert_eq!(resolver.wants_commit(), !anchored);
            let asked = (0..16).any(|_| resolver.missing_link(B256::ZERO, None) == Some((k, 20)));
            assert!(asked, "anchored: {anchored}");
            if !anchored {
                let own = commit_qc(30, m);
                assert_eq!(resolver.admit_commit(&own), CommitAdmission::Extends);
                resolver.advance(m, 30);
                take_ready(&resolver);
                assert_eq!(resolver.verdict(next, None), Verdict::Allow);
            }
            assert_eq!(resolver.pending(), vec![(20, k)]);
            assert!(!resolver.diverged());
            store.put(k, raw.to_vec());
            take_ready(&resolver);
            assert!(resolver.diverged(), "anchored: {anchored}");
        }
    }

    /// The same views, K beside the marker's chain and without a header. That chain's
    /// headers have views below, at and above K's certificate, which says nothing: only
    /// when they are here down to the earlier marker of view 10 it is the fork.
    #[test]
    fn a_commit_is_beside_a_chain_only_when_it_is_linked_to_an_earlier_commit() {
        for block_view in [12, 20] {
            let store = Arc::new(Store::default());
            let main = build(&store, 10, 1);
            let low = put_in_view(&store, main[10], 11, 11);
            let other = put_in_view(&store, low, 12, block_view);
            let c = put_in_view(&store, other, 13, 26);
            let next = put_in_view(&store, c, 14, 27);
            let resolver = resolver(store.clone(), at(&main, 10));
            resolver.advance(c, 26);
            let raw = store.remove(&low).unwrap();
            let k = B256::repeat_byte(0x71);
            resolver.offer_commit(&commit_qc(20, k));
            take_ready(&resolver);
            assert!(!resolver.diverged(), "{block_view}");
            assert_eq!(resolver.pending(), vec![(20, k)]);
            assert_eq!(resolver.verdict(next, None), Verdict::Allow);
            store.put(low, raw.to_vec());
            take_ready(&resolver);
            assert!(resolver.diverged(), "{block_view}");
            let stopped = Verdict::Refuse(Refuse::Diverged);
            assert_eq!(resolver.verdict(next, None), stopped);
        }
    }

    /// The anchor's header is missing and C's chain has another block at the recorded
    /// height. The walk down to genesis takes several turns and holds no vote: the
    /// anchor is on that chain, or it is the fork.
    #[test]
    fn an_anchor_without_its_header_is_decided_by_the_headers_down_to_genesis() {
        let store = Arc::new(Store::default());
        let main = build(&store, 5 * WALK_BUDGET, 1);
        let fork = build(&store, 12, 2);
        let top = main.len() - 2;
        for anchor in [main[12], fork[12]] {
            let raw = store.remove(&anchor).unwrap();
            let resolver = MarkerResolver::new(at(&main, top), seed_chain(store.clone()))
                .with_anchor_height(Some(13))
                .with_seed_sources(vec![(SeedSource::Cp1Anchor, commit_qc(12, anchor))]);
            let mut turns = 0;
            while !locked(&resolver.below).is_empty() {
                assert_eq!(resolver.verdict(main[top + 1], None), Verdict::Allow);
                resolver.redecide_pending();
                let below = locked(&resolver.below);
                assert!(
                    below.iter().all(|check| !check.waiting),
                    "no header missing"
                );
                drop(below);
                turns += 1;
                assert!(turns < 30);
            }
            assert!(turns > 1, "the walk took more than one turn");
            assert_eq!(resolver.diverged(), anchor == fork[12]);
            let after = resolver.verdict(main[top + 1], None);
            assert_eq!(after == Verdict::Allow, anchor == main[12]);
            store.put(anchor, raw.to_vec());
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
        store.remove(&main[10]).unwrap();
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (count, headers) = (Arc::clone(&reads), store.clone());
        let links = HashBoundLinks::new(move |hash: &B256| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            headers.0.lock().unwrap().get(hash).cloned()
        });
        let resolver = MarkerResolver::new(at(&main, 800), links);
        let own = store.remove(&fork[20]).unwrap();
        for late in [commit_qc(20, fork[20]), commit_qc(25, main[25])] {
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
        resolver.offer_commit(&commit_qc(25, main[25]));
        resolver.offer_commit(&commit_qc(800, main[800]));
        take_ready(&resolver);
        assert!(reads.load(std::sync::atomic::Ordering::Relaxed) < 20);
        store.put(fork[20], own.to_vec());
        resolver.offer_commit(&commit_qc(25, main[25]));
        take_ready(&resolver);
        assert!(resolver.diverged());
    }

    /// C's child has a commit of a lower view than C's own: the fork, whichever comes first.
    #[test]
    fn a_child_of_c_with_a_commit_of_a_lower_view_is_the_fork() {
        for c_first in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 50, 1);
            let resolver = resolver(store, at(&main, 45));
            let mut commits = [commit_qc(45, main[45]), commit_qc(44, main[46])];
            if !c_first {
                commits.reverse();
            }
            resolver.offer_commit(&commits[0]);
            take_ready(&resolver);
            assert!(!resolver.diverged());
            resolver.offer_commit(&commits[1]);
            assert!(resolver.diverged(), "{c_first}");
        }
    }

    /// The certificates that a flag or the evidence holds.
    fn certificates(flag: &DivergenceFlag) -> Vec<QuorumCertificate> {
        [
            &flag.head_qc_bincode_hex,
            &flag.commit_qc_bincode_hex,
            &flag.low_qc_bincode_hex,
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(|text| bincode::deserialize(&hex::decode(text).unwrap()).unwrap())
        .collect()
    }

    fn evidence_in(dir: &std::path::Path) -> Vec<QuorumCertificate> {
        let bytes = std::fs::read(dir.join(FORK_EVIDENCE_FILE)).unwrap();
        certificates(&serde_json::from_slice(&bytes).unwrap())
    }

    /// Two Round-1 certificates of one view, and a commit of another view for the first
    /// one's block: the evidence holds the two of that view.
    #[test]
    fn two_certificates_of_one_view_are_both_in_the_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let side = build(&store, 12, 2);
        let resolver = resolver(store, at(&main, 3))
            .with_divergence_flag(dir.path().join(DIVERGENCE_FLAG_FILE));
        resolver.offer_commit(&commit_qc(21, main[10]));
        let two = [vote_domain_qc(20, main[10]), vote_domain_qc(20, side[10])];
        resolver.note_fork(&two[0], &two[1]);
        assert_eq!(evidence_in(dir.path()), two);
    }

    /// Two commits of one view are recorded as that, also when their headers are here or one
    /// block has a commit of another view too.
    #[test]
    fn two_commits_of_one_view_are_recorded_as_that() {
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let side = build(&store, 12, 2);
        let (m, k) = (B256::repeat_byte(1), B256::repeat_byte(2));
        for commits in [
            vec![(20, main[10]), (20, side[10])],
            vec![(10, m), (20, m), (10, k)],
            vec![(10, m), (20, m), (20, k)],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
            let resolver = resolver(store.clone(), at(&main, 3)).with_divergence_flag(flag.clone());
            for (view, block) in commits {
                assert!(!resolver.diverged());
                resolver.offer_commit(&commit_qc(view, block));
            }
            let recorded = load_divergence_flag(&flag).unwrap().unwrap().1.unwrap();
            assert_eq!(recorded.reason, "two_blocks_in_one_view");
        }
    }

    /// The marker names C's commit of view 12 and the snapshot an earlier one of view 5 for
    /// the same block. A commit of view 10 for another block that comes after the start is
    /// the fork, without its header and with the headers below C missing.
    #[test]
    fn an_earlier_commit_of_the_head_among_the_sources_counts() {
        for with_the_earlier in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 12, 1);
            for hash in &main[1..10] {
                store.remove(hash);
            }
            let c = Marker::Committed {
                hash: main[10],
                view: 12,
            };
            let earlier = (SeedSource::SnapshotCommit, commit_qc(5, main[10]));
            let sources = with_the_earlier.then_some(earlier).into_iter().collect();
            let resolver = resolver(store, c)
                .with_start(Some(commit_qc(12, main[10])), None)
                .with_seed_sources(sources);
            assert!(!resolver.diverged());
            resolver.offer_commit(&commit_qc(10, B256::repeat_byte(0x71)));
            assert_eq!(resolver.diverged(), with_the_earlier);
        }
    }

    /// The headers of commit K and of the later one come one after the other, no links
    /// between them: the fork with the second, in either order.
    #[test]
    fn late_headers_of_two_commits_show_the_fork() {
        for k_first in [true, false] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let side = build(&store, 30, 2);
            let mut late = [main[20], side[21]].map(|hash| (hash, store.remove(&hash).unwrap()));
            for hash in main[4..].iter().chain(&side[4..]) {
                store.remove(hash);
            }
            let resolver = resolver(store.clone(), at(&main, 3));
            resolver.offer_commit(&commit_qc(20, main[20]));
            resolver.offer_commit(&commit_qc(30, side[21]));
            if !k_first {
                late.reverse();
            }
            for (hash, raw) in late {
                take_ready(&resolver);
                assert!(!resolver.diverged());
                store.put(hash, raw.to_vec());
            }
            take_ready(&resolver);
            assert!(resolver.diverged(), "{k_first}");
        }
    }

    /// 70 commits wait above C. One that is not above C is the fork still, with C's own
    /// certificate in the evidence; and so is one between two of another block.
    #[test]
    fn many_waiting_commits_hide_no_fork() {
        for with_c in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(Store::default());
            let main = build(&store, 12, 1);
            let side = build(&store, 12, 2);
            let c = commit_qc(3, main[3]);
            let resolver = resolver(store, at(&main, 3))
                .with_divergence_flag(dir.path().join(DIVERGENCE_FLAG_FILE))
                .with_start(Some(c.clone()), None);
            for n in 100..170u8 {
                resolver.offer_commit(&commit_qc(n.into(), B256::repeat_byte(n)));
            }
            let (m, k) = (B256::repeat_byte(1), B256::repeat_byte(2));
            let (offered, held) = if with_c {
                let b = commit_qc(200, side[3]);
                (vec![b.clone()], vec![c, b])
            } else {
                let (low, high) = (commit_qc(5, m), commit_qc(12, m));
                let k = commit_qc(10, k);
                let offered = vec![low.clone(), high.clone(), k.clone()];
                (offered, vec![k, high, low])
            };
            for commit in &offered {
                assert!(!resolver.diverged());
                resolver.offer_commit(commit);
            }
            assert!(resolver.diverged(), "{with_c}");
            assert_eq!(evidence_in(dir.path()), held);
        }
    }

    /// Commit K of view 20 and a certificate of view 30 for block B, with no links between
    /// them: B not above K's height, or one higher on another parent, is the fork, in either
    /// order. Two higher, or K's child, it says nothing.
    #[test]
    fn a_certificate_of_a_higher_view_is_compared_by_the_heights() {
        for (height, own_chain, fork) in [
            (19, false, true),
            (20, false, true),
            (21, false, true),
            (22, false, false),
            (19, true, true),
            (21, true, false),
            (22, true, false),
        ] {
            for k_first in [true, false] {
                let store = Arc::new(Store::default());
                let main = build(&store, 30, 1);
                let side = build(&store, 30, 2);
                let b = if own_chain {
                    main[height]
                } else {
                    side[height]
                };
                for block in main.iter().chain(&side) {
                    if ![main[20], b, main[3]].contains(block) {
                        store.remove(block);
                    }
                }
                let resolver = resolver(store, at(&main, 3));
                let mut commits = [commit_qc(20, main[20]), commit_qc(30, b)];
                if !k_first {
                    commits.reverse();
                }
                for commit in &commits {
                    assert!(!resolver.diverged());
                    resolver.offer_commit(commit);
                    take_ready(&resolver);
                }
                let at = format!("{height} {own_chain} {k_first}");
                assert_eq!(resolver.diverged(), fork, "{at}");
            }
        }
    }

    /// Block M has commits of views 5 and 12, and K one of view 10 without a header: the
    /// fork in every order, and as sources of a start. Without the one of view 5, without K,
    /// or with K above both there is none.
    #[test]
    fn a_commit_between_two_of_one_block_is_the_fork() {
        let k = B256::repeat_byte(0x71);
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            for (views, left_out, fork) in [
                ([5, 10, 12], None, true),
                ([5, 10, 12], Some(0), false),
                ([5, 10, 12], Some(1), false),
                ([5, 14, 12], None, false),
            ] {
                let store = Arc::new(Store::default());
                let main = build(&store, 12, 1);
                store.remove(&main[5]);
                let resolver = resolver(store, at(&main, 3));
                let blocks = [main[10], k, main[10]];
                for one in order.into_iter().filter(|one| Some(*one) != left_out) {
                    resolver.offer_commit(&commit_qc(views[one], blocks[one]));
                    take_ready(&resolver);
                }
                let at = format!("{order:?} {views:?} {left_out:?}");
                assert_eq!(resolver.diverged(), fork, "{at}");
            }
        }
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        store.remove(&main[5]);
        let inputs = SeedInputs {
            marker: Some(Ok(commit_qc(5, main[10]))),
            snapshot_commit: Some(commit_qc(10, k)),
            lock: Some(commit_qc(12, main[10])),
            head: Some(main[11]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let got = seed(&inputs, &seed_chain(store.clone()));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store))
            .with_start(got.commit, inputs.head)
            .with_seed_sources(got.others);
        assert!(resolver.diverged());
    }

    /// The start's lower sources wait too, and no more is written than a start reads: the
    /// lowest go.
    #[test]
    fn the_waiting_certificates_stay_within_what_a_start_reads() {
        const KEPT: usize = crate::waiting_commits::WAITING_COMMITS_KEPT;
        let store = Arc::new(Store::default());
        let main = build(&store, 5, 1);
        // The headers do not lead down to genesis.
        store.remove(&main[2]).unwrap();
        let one = commit_qc(9000, main[3]);
        for count in [3, KEPT + 10] {
            let sources = (1..=count as u64)
                .map(|n| QuorumCertificate {
                    view: n,
                    block_hash: B256::left_padding_from(&(1000 + n).to_be_bytes()),
                    ..one.clone()
                })
                .map(|qc| (SeedSource::WaitingCommit, qc))
                .collect();
            let marker = Marker::Committed {
                hash: main[3],
                view: one.view,
            };
            let resolver = resolver(store.clone(), marker)
                .with_start(Some(one.clone()), None)
                .with_seed_sources(sources);
            assert!(!resolver.diverged());
            let views: Vec<u64> = resolver.waiting_now().iter().map(|qc| qc.view).collect();
            let first = (count + 1).saturating_sub(KEPT) as u64 + 1;
            let expected: Vec<u64> = (first..=count as u64).chain([9000]).collect();
            assert_eq!(views, expected, "{count}");
        }
    }

    /// 200 commits waited and are placed together: the next one brings the kept certificates
    /// back to their bound at once.
    #[test]
    fn the_kept_certificates_come_back_to_their_bound() {
        let store = Arc::new(Store::default());
        let main = build(&store, 220, 1);
        let raw = store.remove(&main[5]).unwrap();
        let resolver = resolver(store.clone(), at(&main, 3));
        for (view, block) in (6..=205).zip(&main[6..]) {
            let commit = commit_qc(view, *block);
            assert_eq!(resolver.admit_commit(&commit), CommitAdmission::Pending);
        }
        assert!(locked(&resolver.certified).len() >= 200);
        store.put(main[5], raw.to_vec());
        let top = commit_qc(205, main[205]);
        assert_eq!(resolver.admit_commit(&top), CommitAdmission::Extends);
        resolver.advance(top.block_hash, top.view);
        for _ in 0..200 {
            assert!(resolver.redecide_pending().is_empty());
        }
        assert_eq!(resolver.pending_commits(), 0);
        assert!(locked(&resolver.certified).len() >= 200);
        resolver.offer_commit(&commit_qc(206, main[206]));
        assert_eq!(locked(&resolver.certified).len(), SETTLED_KEPT);
        assert!(!resolver.diverged());
    }

    /// Only the anchor above marker M has a certificate of a higher view than commit K on
    /// the way between them; M has none, or one of a lower view: an ordinary chain.
    #[test]
    fn the_view_of_a_covering_certificate_is_not_the_markers_own() {
        for own in [None, Some(5)] {
            let store = Arc::new(Store::default());
            let main = build(&store, 31, 1);
            let inputs = SeedInputs {
                marker: own.map(|view| Ok(commit_qc(view, main[10]))),
                cp1_anchor: Some(commit_qc(20, main[30]).into()),
                head: Some(main[10]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &seed_chain(store.clone()));
            let resolver = MarkerResolver::new(got.marker, seed_chain(store))
                .with_start(got.commit, inputs.head)
                .with_seed_sources(got.others);
            resolver.offer_commit(&commit_qc(12, main[20]));
            take_ready(&resolver);
            assert!(!resolver.diverged(), "{own:?}");
            assert_eq!(resolver.verdict(main[31], None), Verdict::Allow);
        }
    }

    /// The evidence cannot be written: the flag holds both certificates, and the next start
    /// puts the evidence into its file. That file alone halts then. A file that cannot be
    /// read is an error and changes nothing; one that cannot be parsed halts.
    #[test]
    fn a_start_halts_on_the_evidence_or_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        let evidence = dir.path().join(FORK_EVIDENCE_FILE);
        let blocker = flag_tmp(&evidence);
        std::fs::create_dir(&blocker).unwrap();
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let side = build(&store, 12, 2);
        let resolver = resolver(store, at(&main, 3)).with_divergence_flag(flag.clone());
        let commits = [commit_qc(10, main[10]), commit_qc(11, side[10])];
        commits
            .iter()
            .for_each(|commit| resolver.offer_commit(commit));
        assert!(flag.exists() && !evidence.exists());
        assert!(
            load_divergence_flag(&flag).is_err(),
            "a directory is no file"
        );
        assert!(flag.exists() && !evidence.exists());
        std::fs::remove_dir(&blocker).unwrap();

        for halt_file in [true, false] {
            let (marker, found) = load_divergence_flag(&flag).unwrap().unwrap();
            let found = found.unwrap();
            let (head, commit) = (main[10], side[10]);
            assert_eq!(marker, Marker::Diverged { head, commit });
            assert_eq!(certificates(&found), commits);
            assert!(evidence.exists());
            if halt_file {
                std::fs::remove_file(&flag).unwrap();
            }
        }
        std::fs::write(&evidence, b"{").unwrap();
        let (marker, found) = load_divergence_flag(&flag).unwrap().unwrap();
        assert!(matches!(marker, Marker::Diverged { .. }) && found.is_none());
        std::fs::remove_file(&evidence).unwrap();
        assert!(load_divergence_flag(&flag).unwrap().is_none());
        std::fs::create_dir(&evidence).unwrap();
        assert!(load_divergence_flag(&flag).is_err());
        assert!(!flag.exists());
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
        // One that stands lower does not reach C's height: no vote and no alarm.
        let lower = resolver(store.clone(), at(&main, 20));
        lower.note_lock(&vote_domain_qc(25, fork[15]));
        assert!(matches!(lower.verdict(main[21], None), Verdict::Wait(_)));
        assert!(!lower.diverged());
        lower.note_lock(&vote_domain_qc(26, main[21]));
        assert_eq!(lower.verdict(main[22], None), Verdict::Allow);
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

    /// Many commits wait above a long stretch: the walk down the stretch ends, and the
    /// vote goes.
    #[test]
    fn many_waiting_commits_above_a_long_stretch_hold_the_vote_for_some_turns_only() {
        let store = Arc::new(Store::default());
        let top = 2 * WALK_BUDGET as usize + 60;
        let main = build(&store, top as u64 + 1, 1);
        let resolver = resolver(store, at(&main, 10));
        for height in [40].into_iter().chain(top - 2 * WALKS_KEPT..=top) {
            resolver.hold_pending(&commit_qc(height as u64, main[height]), None, None);
        }
        let next = main[top + 1];
        let turns = (0..20).find(|_| resolver.verdict(next, None) == Verdict::Allow);
        assert!(turns.is_some(), "{:?}", resolver.verdict(next, None));
    }

    /// Marker M of view 5, commit X of view 20 linked down to M, headers below M missing.
    /// Commit K of view 10 without a header is not between them: halt, in either order, with
    /// X as a message or as the anchor of a start. K on that way holds nothing.
    #[test]
    fn a_commit_between_two_linked_ones_is_on_the_way_or_the_fork() {
        for on_the_way in [true, false] {
            for (x_first, anchor) in [(true, false), (false, false), (true, true), (false, true)] {
                let at = format!("{on_the_way} {x_first} {anchor}");
                let store = Arc::new(Store::default());
                let main = build(&store, 31, 1);
                for hash in &main[1..10] {
                    store.remove(hash).unwrap();
                }
                let k = if on_the_way {
                    main[20]
                } else {
                    B256::repeat_byte(0x71)
                };
                let (m, k, x) = (
                    commit_qc(5, main[10]),
                    commit_qc(10, k),
                    commit_qc(20, main[30]),
                );
                // K's header is lost after X was placed, or missing from the start.
                let lose = || on_the_way.then(|| store.remove(&main[20]));
                if !x_first {
                    lose();
                }
                let inputs = SeedInputs {
                    marker: Some(Ok(m)),
                    snapshot_commit: (anchor && !x_first).then(|| k.clone()),
                    cp1_anchor: anchor.then(|| x.clone().into()),
                    head: Some(main[10]),
                    chain_has_blocks: true,
                    ..Default::default()
                };
                let got = seed(&inputs, &seed_chain(store.clone()));
                let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                    .with_seed_sources(got.others);
                if !anchor {
                    let order = if x_first { [&x, &k] } else { [&k, &x] };
                    for commit in order {
                        resolver.offer_commit(commit);
                        take_ready(&resolver);
                        lose();
                    }
                } else if x_first {
                    lose();
                    resolver.offer_commit(&k);
                }
                take_ready(&resolver);
                assert_eq!(resolver.diverged(), !on_the_way, "{at}");
                if on_the_way && x_first {
                    let c = Marker::Committed {
                        hash: main[30],
                        view: 20,
                    };
                    assert_eq!(resolver.marker(), c, "{at}");
                    assert_eq!(resolver.verdict(main[31], None), Verdict::Allow, "{at}");
                }
            }
        }
    }

    /// The anchor stands above the marker on its chain. A block on a branch that leaves
    /// below the anchor gets no vote, and a verified commit there is the fork, at the first
    /// start and at the next one.
    #[test]
    fn a_branch_below_a_linked_anchor_gets_no_vote_and_its_commit_halts() {
        for lower_view in [false, true] {
            let store = Arc::new(Store::default());
            let main = build(&store, 31, 1);
            let mut fork = main[..=15].to_vec();
            for height in 16..=31 {
                fork.push(put_on(&store, fork[height - 1], height as u64, 9));
            }
            let inputs = SeedInputs {
                marker: Some(Ok(commit_qc(5, main[10]))),
                cp1_anchor: Some(commit_qc(20, main[30]).into()),
                head: Some(main[10]),
                chain_has_blocks: true,
                ..Default::default()
            };
            for start in 0..2 {
                let got = seed(&inputs, &seed_chain(store.clone()));
                let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                    .with_seed_sources(got.others);
                assert_eq!(resolver.verdict(main[31], None), Verdict::Allow);
                for block in [fork[20], fork[31]] {
                    assert_ne!(resolver.verdict(block, None), Verdict::Allow, "{start}");
                    assert_ne!(resolver.child_verdict(block), Verdict::Allow, "{start}");
                }
                assert!(!resolver.diverged());
                let (view, height) = if lower_view { (10, 20) } else { (25, 31) };
                resolver.offer_commit(&commit_qc(view, fork[height]));
                take_ready(&resolver);
                assert!(resolver.diverged(), "{start}");
            }
        }
    }

    /// Only the anchor is known; the search for K of view 10 has gone past block M to a
    /// missing header. M's own certificate of view 5 comes later: K is compared at once.
    #[test]
    fn a_late_certificate_of_a_lower_block_ends_the_search_that_passed_it() {
        let store = Arc::new(Store::default());
        let main = build(&store, 31, 1);
        for hash in &main[1..=5] {
            store.remove(hash).unwrap();
        }
        let c = Marker::Committed {
            hash: main[30],
            view: 20,
        };
        let resolver = resolver(store, c);
        let k = B256::repeat_byte(0x71);
        resolver.offer_commit(&commit_qc(10, k));
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![(10, k)]);
        assert_eq!(resolver.verdict(main[31], None), Verdict::Allow);
        // One above K's view says nothing about K.
        resolver.offer_commit(&commit_qc(15, main[25]));
        take_ready(&resolver);
        assert_eq!(resolver.pending(), vec![(10, k)]);
        assert!(!resolver.diverged());
        resolver.offer_commit(&commit_qc(5, main[10]));
        take_ready(&resolver);
        assert!(resolver.diverged());
    }

    /// K, a commit of a lower view than C's, is on another chain, and the search for it down
    /// C's chain takes several turns. Until it is through, blocks on C go and none beside C
    /// does, also one of K's branch that stands above C's height; then nothing goes.
    #[test]
    fn a_search_that_takes_turns_lets_nothing_go_beside_c() {
        let store = Arc::new(Store::default());
        let top = 3 * WALK_BUDGET as usize;
        let main = build(&store, top as u64 + 1, 1);
        let k = put_on(&store, main[21], 22, 7);
        let mut branch = vec![k];
        for height in 23..=top as u64 + 1 {
            branch.push(put_on(&store, *branch.last().unwrap(), height, 7));
        }
        let mut resolver = resolver(store.clone(), at(&main, 10));
        resolver.advance(main[top], top as u64);
        store.remove(&k).unwrap();
        resolver.offer_commit(&commit_qc(22, k));
        resolver.redecide_every = std::time::Duration::from_secs(3600);
        for turn in 0..4 {
            assert!(resolver.redecide_pending().is_empty());
            let searching = turn < 2;
            assert_eq!(resolver.diverged(), !searching, "{turn}");
            let own = resolver.verdict(main[top + 1], None);
            assert_eq!(own == Verdict::Allow, searching, "{turn}: {own:?}");
            for beside in &branch[branch.len() - 2..] {
                assert_ne!(resolver.verdict(*beside, None), Verdict::Allow);
                assert_ne!(resolver.child_verdict(*beside), Verdict::Allow);
            }
            *locked(&resolver.redecided_at) = None;
        }
    }

    /// K, a commit of a block without its header here, is on C's chain and is found by its
    /// hash: also where a header above it carries the commit of a block below it, and where
    /// its block has an earlier commit of its own.
    #[test]
    fn a_commit_is_found_by_its_hash_before_the_search_ends() {
        let store = Arc::new(Store::default());
        let main = build(&store, 31, 1);
        store.remove(&main[22]).unwrap();
        let mut chain = seed_chain(store.clone());
        chain.embedded.insert(main[24], h2_commit_qc(20, main[20]));
        let carried = MarkerResolver::new(at(&main, 30), chain).with_reseed(identity(), set());
        carried.offer_commit(&commit_qc(25, main[22]));
        take_ready(&carried);
        assert!(!carried.diverged());
        assert!(carried.pending().is_empty());

        let store = Arc::new(Store::default());
        let main = build(&store, 31, 1);
        let resolver = resolver(store.clone(), at(&main, 22));
        resolver.advance(main[30], 30);
        store.remove(&main[22]).unwrap();
        resolver.offer_commit(&commit_qc(25, main[22]));
        take_ready(&resolver);
        assert!(!resolver.diverged());
        assert!(resolver.pending().is_empty());
    }

    /// C has no header here, and one between it and two waiting commits is missing: the
    /// lower one, without a header too, is not said to be on another chain.
    #[test]
    fn a_gap_above_a_bare_head_says_nothing_of_a_waiting_commit() {
        let store = Arc::new(Store::default());
        let main = build(&store, 31, 1);
        for height in [10, 15] {
            store.remove(&main[height]).unwrap();
        }
        let resolver = resolver(store, at(&main, 10));
        resolver.offer_commit(&commit_qc(12, main[12]));
        resolver.offer_commit(&commit_qc(30, main[30]));
        assert_ne!(resolver.verdict(main[31], None), Verdict::Allow);
        assert!(resolver.pending_map().values().all(|entry| !entry.suspect));
    }

    /// Many old commits arrive while a search waits at a missing header: it does not walk
    /// its way again for any of them.
    #[test]
    fn old_commits_do_not_make_a_search_walk_again() {
        let store = Arc::new(Store::default());
        let main = build(&store, 901, 1);
        for hash in &main[1..100] {
            store.remove(hash).unwrap();
        }
        let many = 800..840usize;
        let k = B256::repeat_byte(0x71);
        let took = [false, true].map(|searching| {
            let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (count, headers) = (Arc::clone(&reads), store.clone());
            let links = HashBoundLinks::new(move |hash: &B256| {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                headers.0.lock().unwrap().get(hash).cloned()
            });
            let resolver = MarkerResolver::new(at(&main, 900), links);
            if searching {
                resolver.offer_commit(&commit_qc(750, k));
                take_ready(&resolver);
            }
            reads.store(0, std::sync::atomic::Ordering::Relaxed);
            for height in many.clone() {
                resolver.offer_commit(&commit_qc(height as u64, main[height]));
                take_ready(&resolver);
            }
            let left = if searching { vec![(750, k)] } else { vec![] };
            assert_eq!(resolver.pending(), left);
            assert!(!resolver.diverged());
            let took = reads.load(std::sync::atomic::Ordering::Relaxed);
            if searching {
                // One below K's view ends the search where it is.
                resolver.offer_commit(&commit_qc(700, main[700]));
                take_ready(&resolver);
                assert!(resolver.diverged());
            }
            took
        });
        let more = took[1].saturating_sub(took[0]);
        assert!(more < 50 * many.len() as u64, "{took:?}");
    }

    /// C has no header here and commit X stands more than one turn above it. The way down
    /// to C was walked while K's header was here, which is gone since. K is passed by only
    /// when the walk that looks for it ends at C: until then nothing is decided.
    #[test]
    fn a_kept_way_to_a_bare_head_does_not_pass_by_a_waiting_commit() {
        for on_the_way in [true, false] {
            let store = Arc::new(Store::default());
            let top = 3000;
            let main = build(&store, top as u64 + 1, 1);
            store.remove(&main[10]).unwrap();
            let resolver = resolver(store.clone(), at(&main, 10));
            let x = commit_qc(top as u64, main[top]);
            let through = (0..4).any(|_| resolver.shown_to_extend(x.block_hash, None, main[10]));
            assert!(through);
            let k = if on_the_way {
                store.remove(&main[100]).unwrap();
                main[100]
            } else {
                B256::repeat_byte(0x71)
            };
            for commit in [&commit_qc(100, k), &x] {
                assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
            }
            assert!(!resolver.diverged(), "the walk is not through");
            for _ in 0..4 {
                take_ready(&resolver);
            }
            assert_eq!(resolver.diverged(), !on_the_way);
            if on_the_way {
                assert_eq!(resolver.marker(), at(&main, top));
                assert_eq!(resolver.pending(), vec![]);
                assert_eq!(resolver.verdict(main[top + 1], None), Verdict::Allow);
            }
        }
    }

    /// Nobody may have C's header. The gap between the waiting commit and C is asked for as
    /// well, and with it here down to genesis the fork is found without C's header.
    #[test]
    fn the_gap_above_a_bare_head_is_asked_for_too() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let gap = store.remove(&main[15]).unwrap();
        let c = B256::repeat_byte(0x71);
        let resolver = resolver(store.clone(), Marker::Committed { hash: c, view: 10 });
        let x = commit_qc(25, main[25]);
        assert_eq!(resolver.admit_commit(&x), CommitAdmission::Pending);
        let asked: std::collections::BTreeSet<_> = (0..16)
            .filter_map(|_| resolver.missing_link(B256::ZERO, None))
            .collect();
        assert_eq!(asked, [(main[15], 0), (c, 10)].into_iter().collect());
        assert!(!resolver.diverged());
        store.put(main[15], gap.to_vec());
        take_ready(&resolver);
        assert!(resolver.diverged());
    }

    /// Commit K stands above C on another chain, or beside the way of a newer commit X.
    /// The header that shows it comes between two looks of a running node: no vote goes
    /// before the alarm.
    #[test]
    fn no_vote_goes_out_between_the_header_and_the_alarm() {
        for newer in [false, true] {
            let store = Arc::new(Store::default());
            let main = build(&store, 40, 1);
            let mut fork = main[..=12].to_vec();
            for height in 13..=18 {
                fork.push(put_on(&store, fork[height - 1], height as u64, 9));
            }
            let late = if newer { main[22] } else { fork[17] };
            let raw = store.remove(&late).unwrap();
            if newer {
                store.remove(&fork[18]).unwrap();
            }
            let mut resolver = resolver(store.clone(), at(&main, 15));
            let mut commits = vec![commit_qc(18, fork[18])];
            commits.extend(newer.then(|| commit_qc(25, main[25])));
            for commit in &commits {
                assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
            }
            take_ready(&resolver);
            resolver.redecide_every = REDECIDE_EVERY;
            *locked(&resolver.redecided_at) = Some(std::time::Instant::now());
            store.put(late, raw.to_vec());
            let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !resolver.diverged() {
                assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
                assert!(std::time::Instant::now() < end, "never decided");
                std::thread::sleep(std::time::Duration::from_millis(5));
                take_ready(&resolver);
            }
            assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
        }
    }

    /// Commit X of view 25 has its header here and a link below it is missing; commit K of
    /// view 18 comes with its header and becomes C. No vote goes to X's chain before the
    /// link is here, in the running member as after a start. Then it goes, or it is the
    /// fork.
    #[test]
    fn a_gap_above_the_committed_head_holds_the_vote_on_the_newer_commit() {
        for restart in [false, true] {
            for on_the_way in [true, false] {
                let store = Arc::new(Store::default());
                let main = build(&store, 30, 1);
                let mut fork = main[..=12].to_vec();
                for height in 13..=18 {
                    fork.push(put_on(&store, fork[height - 1], height as u64, 9));
                }
                let k = if on_the_way { main[18] } else { fork[18] };
                let own = store.remove(&k).unwrap();
                let gap = store.remove(&main[22]).unwrap();
                let mut resolver = resolver(store.clone(), at(&main, 10));
                let (low, high) = (commit_qc(18, k), commit_qc(25, main[25]));
                for commit in [&low, &high] {
                    assert_eq!(resolver.admit_commit(commit), CommitAdmission::Pending);
                }
                assert_ne!(resolver.verdict(main[26], None), Verdict::Allow);
                store.put(k, own.to_vec());
                take_ready(&resolver);
                let c = Marker::Committed { hash: k, view: 18 };
                assert_eq!(resolver.marker(), c);
                if restart {
                    let inputs = SeedInputs {
                        marker: Some(Ok(low.clone())),
                        lock: Some(high.clone()),
                        head: Some(k),
                        chain_has_blocks: true,
                        ..Default::default()
                    };
                    let got = seed(&inputs, &seed_chain(store.clone()));
                    assert_eq!(got.marker, c);
                    resolver = MarkerResolver::new(got.marker, resolver.links)
                        .with_seed_sources(got.others);
                }
                assert_eq!(resolver.pending(), vec![(25, main[25])]);
                for verdict in [
                    resolver.verdict(main[26], None),
                    resolver.child_verdict(main[25]),
                ] {
                    assert!(matches!(verdict, Verdict::Wait(_)), "{verdict:?}");
                }
                assert!(!resolver.diverged());
                store.put(main[22], gap.to_vec());
                take_ready(&resolver);
                assert_eq!(resolver.diverged(), !on_the_way);
                let verdict = resolver.verdict(main[26], None);
                assert_eq!(verdict == Verdict::Allow, on_the_way, "{verdict:?}");
            }
        }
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
    /// the next decision is due and after C moved; with a header missing above it too.
    /// On the way it holds nothing.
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
            assert!(matches!(verdict, Verdict::Wait(_)), "a header is missing");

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

            // C moves to the higher one: the headers down to an earlier commit decide.
            resolver.advance(main[top], top as u64);
            resolver.redecide_every = std::time::Duration::ZERO;
            for _ in 0..8 {
                take_ready(&resolver);
            }
            assert_eq!(resolver.diverged(), !own_chain);
            assert_eq!(resolver.verdict(next, None) == Verdict::Allow, own_chain);
        }
    }

    /// With no commit yet: a header of the way looked through carries a second block in
    /// the known commit's view. A commit held then, whose header is missing, is compared
    /// with the one that becomes C.
    #[test]
    fn commits_held_before_the_first_one_are_compared_too() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let mut chain = seed_chain(store.clone());
        let second = h2_commit_qc(24, B256::repeat_byte(0x71));
        chain.embedded.insert(main[25], second);
        let resolver = MarkerResolver::new(Marker::Unavailable, chain)
            .with_reseed(identity(), set())
            .with_start(None, Some(main[26]));
        resolver.offer_commit(&commit_qc(24, B256::repeat_byte(0x72)));
        assert!(!resolver.diverged());
        resolver.look_at_headers();
        assert!(resolver.diverged());

        let resolver =
            MarkerResolver::new(genesis(), seed_chain(store)).with_reseed(identity(), set());
        resolver.offer_commit(&commit_qc(5, B256::repeat_byte(0x73)));
        let high = commit_qc(20, main[20]);
        resolver.offer_commit(&high);
        resolver.advance(main[20], 20);
        resolver.redecide_pending();
        assert!(resolver.diverged());
    }

    /// Below the known commit's view a header's CommitQC is compared with the known one
    /// once the headers are here, and holds no vote until then. Consecutive ones count
    /// as one.
    #[test]
    fn a_lower_commit_in_a_new_blocks_header_is_compared() {
        for fork_from in [None, Some(12), Some(22)] {
            for known_here in [true, false] {
                let store = Arc::new(Store::default());
                let main = build(&store, 30, 1);
                let mut side = main.clone();
                if let Some(from) = fork_from {
                    side.truncate(from);
                    for height in from..=30 {
                        side.push(put_on(&store, side[height - 1], height as u64, 9));
                    }
                }
                let raw = store.remove(&main[28]).unwrap();
                let mut chain = seed_chain(store.clone());
                for height in 23..=26 {
                    let carried = h2_commit_qc(height as u64 - 1, side[height - 1]);
                    chain.embedded.insert(side[height], carried);
                }
                let resolver =
                    MarkerResolver::new(at(&main, 20), chain).with_reseed(identity(), set());
                if known_here {
                    store.put(main[28], raw.to_vec());
                }
                resolver.offer_commit(&commit_qc(28, main[28]));
                resolver.note_lock(&commit_qc(28, main[28]));
                for block in &side[23..=26] {
                    resolver.note_block(*block);
                    assert!(locked(&resolver.below).len() <= 2);
                }
                // Off C's chain it is found without the known one's header.
                if fork_from == Some(12) {
                    assert!(resolver.diverged());
                    continue;
                }
                if !known_here {
                    assert!(!resolver.diverged());
                    assert_ne!(resolver.verdict(main[29], Some(main[28])), Verdict::Allow);
                    store.put(main[28], raw.to_vec());
                    take_ready(&resolver);
                }
                assert_eq!(resolver.diverged(), fork_from.is_some(), "{fork_from:?}");
                assert_eq!(locked(&resolver.below).len(), 0);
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

    fn seed<C: ChainView + EmbeddedQcs>(inputs: &SeedInputs, chain: &C) -> Seed {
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
            waiting: Vec::new(),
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
        assert_eq!((got.marker, got.record), (at(&fork, 12), None));
        let resolver = MarkerResolver::new(got.marker, seed_chain(store))
            .with_divergence_flag(flag.clone())
            .with_seed_sources(got.others);
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        assert!(flag.exists());
    }

    /// Ruling 60: a marker thousands of blocks below a verified commit, from the snapshot
    /// or a stored header. That commit waits until its headers lead down to the marker,
    /// [`WALK_BUDGET`] a turn, and is C then.
    #[test]
    fn a_stale_marker_far_below_the_highest_commit_is_passed_after_some_turns() {
        let store = Arc::new(Store::default());
        let top = 3000;
        let main = build(&store, top as u64 + 2, 1);
        for from_snapshot in [true, false] {
            let mut chain = seed_chain(store.clone());
            let carried = h2_commit_qc(top as u64, main[top]);
            if !from_snapshot {
                chain.embedded.insert(main[top + 1], carried);
            }
            let inputs = SeedInputs {
                marker: Some(Ok(commit_qc(20, main[20]))),
                snapshot_commit: from_snapshot.then(|| commit_qc(top as u64, main[top])),
                head: Some(main[top + 1]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(got.marker, at(&main, 20));
            let resolver = MarkerResolver::new(got.marker, chain).with_seed_sources(got.others);
            assert_ne!(resolver.verdict(main[top + 2], None), Verdict::Allow);
            let mut turns = 0;
            while resolver.marker() != at(&main, top) {
                take_ready(&resolver);
                turns += 1;
                assert!(turns < 5);
            }
            assert_eq!(resolver.pending_commits(), 0);
            assert_eq!(resolver.verdict(main[top + 2], None), Verdict::Allow);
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
        for sources in [
            "marker",
            "marker, a lower one",
            "marker without its header, a lower one",
            "marker, a higher one",
            "no marker",
        ] {
            let store = Arc::new(Store::default());
            let main = build(&store, 30, 1);
            let fork = build(&store, 30, 3);
            let mut away = vec![fork[22], fork[26]];
            let bare = sources.starts_with("marker without");
            if bare {
                away.push(main[20]);
            }
            let raws: Vec<_> = away
                .into_iter()
                .map(|hash| (hash, store.remove(&hash).unwrap()))
                .collect();
            let (low, mid) = (commit_qc(18, main[18]), commit_qc(20, main[20]));
            let (marker, snapshot_commit) = match sources {
                "marker" => (Some(Ok(mid)), None),
                "marker, a lower one" | "marker without its header, a lower one" => {
                    (Some(Ok(mid)), Some(low))
                }
                "marker, a higher one" => (Some(Ok(low)), Some(mid)),
                _ => (None, Some(mid)),
            };
            let inputs = SeedInputs {
                marker,
                snapshot_commit,
                lock: Some(commit_qc(26, fork[26])),
                head: Some(main[25]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &seed_chain(store.clone()));
            let resolver = MarkerResolver::new(got.marker, seed_chain(store.clone()))
                .with_seed_sources(got.others);
            assert_eq!(resolver.marker(), at(&main, 20), "{sources}");
            let why = if bare {
                Wait::HeadUnknown
            } else {
                Wait::PendingCommit
            };
            assert_eq!(resolver.verdict(main[21], None), Verdict::Wait(why));
            let missing = if bare { (main[20], 20) } else { (fork[26], 26) };
            let asked = (0..16).any(|_| resolver.missing_link(B256::ZERO, None) == Some(missing));
            assert!(asked, "{sources}");
            for (hash, raw) in raws {
                store.put(hash, raw.to_vec());
            }
            assert!(resolver.redecide_pending().is_empty());
            assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        }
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
        assert_eq!(got.marker, at(&main, 15));
        assert!(got.others.iter().any(|(_, qc)| qc.block_hash == fork[19]));
        // One for a block on another chain counts too, against the one on the stored
        // chain.
        chain.embedded.insert(main[19], h2_commit_qc(18, fork[18]));
        let got = seed(&inputs, &chain);
        assert_eq!(got.marker, at(&main, 15));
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

    /// The anchor's own header is missing. Named by C's chain or found at the recorded
    /// height it is placed; another block there writes no flag by the record alone: with
    /// the headers below missing votes go on and it is asked for, and its header decides.
    #[test]
    fn an_anchor_without_its_header_is_placed_by_its_height() {
        let store = Arc::new(Store::default());
        let main = build(&store, 30, 1);
        let fork = build(&store, 30, 2);
        store.remove(&main[8]).unwrap();
        for (block, height, placed) in [
            (main[12], Some(12), true),
            (main[12], Some(13), true),
            (main[12], None, true),
            (fork[12], Some(12), false),
            (fork[12], None, false),
            (fork[12], Some(29), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
            let raw = store.remove(&block).unwrap();
            let resolver = MarkerResolver::new(at(&main, 28), seed_chain(store.clone()))
                .with_anchor_height(height)
                .with_divergence_flag(flag.clone())
                .with_seed_sources(vec![(SeedSource::Cp1Anchor, commit_qc(12, block))]);
            for _ in 0..3 {
                let _ = resolver.redecide_pending();
                assert_eq!(resolver.verdict(main[29], None), Verdict::Allow);
            }
            assert!(!flag.exists() && !resolver.diverged());
            assert_eq!(locked(&resolver.below).is_empty(), placed);
            let asked = resolver.missing_link(B256::ZERO, None);
            assert_eq!(asked, (!placed).then_some((block, 12)));
            assert_eq!(resolver.on_committed_chain(main[28]), Some(true));
            store.put(block, raw.to_vec());
            let _ = resolver.redecide_pending();
            assert_eq!(flag.exists(), !placed);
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
        // The snapshot's commit counts with its header only.
        let link = Link {
            parent: B256::repeat_byte(39),
            height: 40,
        };
        let chain = Rows(HashMap::from([(B256::repeat_byte(40), link)]));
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
            let c = if conflict { at(&main, 5) } else { at(&main, 8) };
            let inputs = SeedInputs {
                marker: Some(Err("checksum mismatch".into())),
                snapshot_commit: Some(commit_qc(8, known)),
                head: Some(main[9]),
                chain_has_blocks: true,
                ..Default::default()
            };
            let got = seed(&inputs, &chain);
            assert_eq!(got.marker, c);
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
        store.remove(&main[5]).unwrap();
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
