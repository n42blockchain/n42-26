//! TC gap: the view certificate by direct request/response
//! (`/rpc/view_cert/1/ssz_snappy`, cross-client rule draft 3, R1-R5).
//!
//! A member whose own Timeout(v) completed TC(v) on the others may never
//! receive that TC by gossip (a byte-identical re-announced Timeout is a
//! gossip duplicate; the members that moved on send nothing more in v). It
//! pulls the certificate instead: it asks members for view `v`, and a member
//! answers with its highest-ranked held certificate when that certificate
//! lets the asker enter a view above `v`.
//!
//! This module holds the wire (codec, body layout, caps), the server's
//! choice of certificate (R2), the decode of a received certificate into
//! its native form (R4: the node then hands it to the consensus engine's
//! gossip verification path), the client's ask schedule (R3) as a pure
//! state machine, and the client's per-member request limiter. The node
//! layer (consensus orchestrator) drives it.
//!
//! The certificate encodings are the view-report ones (kinds 1-3, see
//! [`crate::view_report::ReportCertKind`]); kind 4 (JC) is not used. The
//! body is not signed: a certificate verifies on its own.

use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};

use alloy_primitives::B256;
use futures::prelude::*;
use libp2p::{PeerId, StreamProtocol, request_response};
use n42_consensus::ValidatorSet;
use n42_consensus::protocol::quorum::{
    ConsensusSigningProfile, commit_changes_hash_admissible, verify_commit_qc_with_profile,
    verify_qc_with_profile, verify_tc_with_profile,
};
use n42_primitives::consensus::{H2V4ChainIdentity, QuorumCertificate, TimeoutCertificate};

use crate::gov5_rpc::{encode_framed_payload, read_framed_payload_within};
use crate::h2_bridge::timeout_certificate_from_h2;
use crate::view_report::{
    EnterRule, REPORT_MAX_TC, ReportCandidate, ReportCertKind, ServeRefusal, canonical_qc,
    canonical_tc, native_qc,
};

/// The protocol id. Framed like `/rpc/view_report/1/ssz_snappy` (status
/// framing).
pub const VIEW_CERT_PROTOCOL: &str = "/rpc/view_cert/1/ssz_snappy";
/// The request body: `view u64 LE`, exactly.
pub const VIEW_CERT_REQUEST_LEN: usize = 8;
/// `cert_kind u8 ‖ changes_hash (32) ‖ cert_len u32 LE`.
pub const VIEW_CERT_HEADER: usize = 1 + 32 + 4;
/// The response body cap: the header and the largest TC at 4,096
/// validators (1,292 bytes).
pub const VIEW_CERT_CAP: usize = VIEW_CERT_HEADER + REPORT_MAX_TC;
const _: () = assert!(VIEW_CERT_CAP == 1 + 32 + 4 + 1292);

/// Result code of a response with a certificate.
pub const VIEW_CERT_SUCCESS: u8 = 0x00;
/// Result code of a response without one (status framing,
/// `RESOURCE_UNAVAILABLE`).
pub const VIEW_CERT_RESOURCE_UNAVAILABLE: u8 = crate::sync_v11::result_code::RESOURCE_UNAVAILABLE;

/// A reply not complete within this is a no-reply.
pub const VIEW_CERT_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// R2: a server answers a member at most once per this long (the
/// view_report limit).
pub const VIEW_CERT_SERVE_INTERVAL: Duration = Duration::from_secs(1);
/// R2 global limit (rule draft 6): `G = 2 * (n - 1) + 8` replies per second
/// in total to peers not mapped to a member, where `n` is the validator count of the set of the
/// server's current view (14 at n = 4, 20 at n = 7). The one place that
/// fixes the numbers.
pub const fn view_cert_global_limit(n: usize) -> usize {
    const PER_OTHER_MEMBER: usize = 2;
    const MARGIN: usize = 8;
    PER_OTHER_MEMBER * n.saturating_sub(1) + MARGIN
}

/// R2: the replies admitted in the last [`VIEW_CERT_SERVE_INTERVAL`],
/// across all peers, against [`view_cert_global_limit`].
#[derive(Debug, Default)]
pub struct GlobalReplyLimiter {
    admitted: std::collections::VecDeque<Instant>,
}

impl GlobalReplyLimiter {
    fn prune(&mut self, now: Instant) {
        while self
            .admitted
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= VIEW_CERT_SERVE_INTERVAL)
        {
            self.admitted.pop_front();
        }
    }

    /// Whether one more reply fits under `limit` at `now`. Does not charge.
    pub fn has_room(&mut self, now: Instant, limit: usize) -> bool {
        self.prune(now);
        self.admitted.len() < limit
    }

    /// Charges one admitted reply at `now`.
    pub fn record(&mut self, now: Instant) {
        self.prune(now);
        self.admitted.push_back(now);
    }

    /// Replies admitted within the last interval.
    pub fn in_window(&self) -> usize {
        self.admitted.len()
    }
}

/// R2 (draft 6): the largest committee the per-peer limiter map is sized
/// for. The map must hold at least G + n entries (unmapped peers charged to
/// G, plus the members, whose replies are recorded too); the const check
/// below holds it for every n up to this bound (the deployment target is
/// 100-500 validators).
pub const VIEW_CERT_MAX_SIZED_COMMITTEE: usize = 1024;

const _: () = assert!(
    crate::view_report::ServeLimiter::MAX_STRANGERS
        >= view_cert_global_limit(VIEW_CERT_MAX_SIZED_COMMITTEE) + VIEW_CERT_MAX_SIZED_COMMITTEE,
    "view_cert limiter map smaller than G + n"
);

/// R2 server gate (rule draft 6): any connected peer is served, under two
/// limits. Every peer gets one reply per transport peer and
/// [`VIEW_CERT_SERVE_INTERVAL`] (unmapped peers in a bounded map of
/// [`crate::view_report::ServeLimiter::MAX_STRANGERS`] entries, at least G;
/// entries older than the interval are evicted first, so a full map never
/// refuses what the limits would admit; mapped members are tracked
/// besides it, so the whole map holds at least G + n). Only peers not mapped to a member
/// are also held to [`view_cert_global_limit`] replies per interval, and
/// only their replies count toward it: unmapped peers cannot starve
/// members. A refused request is charged to neither limit.
#[derive(Debug)]
pub struct ViewCertServeGate<C> {
    queue: crate::view_report::ServeQueue<C>,
    global: GlobalReplyLimiter,
}

impl<C> Default for ViewCertServeGate<C> {
    fn default() -> Self {
        Self {
            queue: crate::view_report::ServeQueue::new(
                crate::view_report::ServeLimiter::new(VIEW_CERT_SERVE_INTERVAL),
                crate::view_report::ServeQueue::<()>::MAX_STRANGER_PENDING,
                crate::view_report::ServeQueue::<()>::PENDING_FOR,
            ),
            global: GlobalReplyLimiter::default(),
        }
    }
}

impl<C> ViewCertServeGate<C> {
    /// Admits `peer`'s request at `now` when the validator count of the
    /// current view's set is `committee`; `mapped` says whether the peer is
    /// mapped to a member at this moment. The id hands it to the node
    /// layer. Refused: the reason (for the log and the dropped counter) and
    /// the channel back, to be dropped without a reply.
    pub fn offer(
        &mut self,
        peer: PeerId,
        mapped: bool,
        channel: C,
        now: Instant,
        committee: usize,
    ) -> Result<u64, (&'static str, C)> {
        // Draft 6: the global limit applies to, and counts, unmapped peers
        // only; a member is limited by the per-peer limit alone.
        if !mapped && !self.global.has_room(now, view_cert_global_limit(committee)) {
            return Err(("global_limit", channel));
        }
        match self.queue.offer(peer, mapped, channel, now) {
            Ok(id) => {
                if !mapped {
                    self.global.record(now);
                }
                Ok(id)
            }
            Err((ServeRefusal::RateLimited, channel)) => Err(("rate_limited", channel)),
            Err((ServeRefusal::StrangerQueueFull, channel)) => Err(("queue_full", channel)),
        }
    }

    /// The channel of an admitted request, once (None when expired).
    pub fn take(&mut self, id: u64) -> Option<C> {
        self.queue.take(id)
    }

    /// Requests admitted and not yet answered.
    pub fn pending(&self) -> usize {
        self.queue.pending()
    }

    /// Unmapped replies charged to the global limit in the last interval.
    pub fn global_in_window(&self) -> usize {
        self.global.in_window()
    }
}

/// R3 limits: the client never sends a member a request sooner than this
/// after its previous request to that member, whatever the trigger ((a),
/// (b)). It is above [`VIEW_CERT_SERVE_INTERVAL`] so that transport jitter
/// does not bring two requests under the server's window; a request due
/// sooner is delayed to the earliest allowed instant, never skipped.
pub const VIEW_CERT_CLIENT_INTERVAL: Duration = Duration::from_millis(1050);
/// R3(b): the first asks after the node's own Timeout(v), as offsets from
/// that Timeout.
pub const VIEW_CERT_ASK_OFFSETS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(7),
];
/// R3(b): after the last offset, one ask every this long while in `v`.
pub const VIEW_CERT_ASK_PERIOD: Duration = Duration::from_secs(8);

/// Wire bytes a framed body of `decoded` bytes may take (see
/// `view_report::wire_cap`).
const fn wire_cap(decoded: usize) -> usize {
    decoded + decoded / 6 + 64
}

// ---------------------------------------------------------------- body

/// Why a response body or its certificate is refused before the engine
/// sees it. Every refusal but a void view is a fault of the server (R4: one misbehaviour).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewCertRefusal {
    /// Above [`VIEW_CERT_CAP`].
    Cap,
    /// Shorter than its layout.
    Truncated,
    /// Bytes after the certificate.
    Trailing,
    /// `cert_kind` other than 1-3.
    Kind,
    /// Kind 1 with a non-zero changes_hash, or (H2-v4, ruling A) kind 2
    /// or 3 with one.
    Changes,
    /// The QC or TC does not decode canonically.
    CertDecode,
    /// The QC, or the TC's HighQC, is of a view that is void on this chain: no fault.
    VoidView(u64),
    /// The certificate decodes but its signatures do not verify as the
    /// same certificate received by gossip.
    Signature,
}

impl ViewCertRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cap => "over cap",
            Self::Truncated => "truncated",
            Self::Trailing => "trailing bytes",
            Self::Kind => "unknown kind",
            Self::Changes => "non-zero changes_hash",
            Self::CertDecode => "cert encoding",
            Self::VoidView(_) => "void view",
            Self::Signature => "cert signature",
        }
    }

    /// The check id of the shared vectors (`view_cert_vectors.json`, the
    /// V14-1 ids, and `cert_signature`).
    pub fn check_id(self) -> &'static str {
        match self {
            Self::Cap => "over_cap",
            Self::Truncated | Self::Trailing => "body_length",
            Self::Kind => "unknown_kind",
            Self::Changes => "changes_hash",
            Self::CertDecode => "cert_encoding",
            Self::VoidView(_) => "void_view",
            Self::Signature => "cert_signature",
        }
    }
}

impl std::fmt::Display for ViewCertRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A response body: `cert_kind ‖ changes_hash ‖ cert_len ‖ cert`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewCertBody {
    /// Raw `cert_kind`; 1-3 after [`Self::decode`].
    pub kind: u8,
    pub changes_hash: B256,
    pub cert: Vec<u8>,
}

impl ViewCertBody {
    /// Caps, layout and kind; no trailing bytes. The certificate itself is
    /// decoded by [`decode_view_cert`].
    pub fn decode(body: &[u8]) -> Result<Self, ViewCertRefusal> {
        if body.len() > VIEW_CERT_CAP {
            return Err(ViewCertRefusal::Cap);
        }
        if body.len() < VIEW_CERT_HEADER {
            return Err(ViewCertRefusal::Truncated);
        }
        let cert_len = u32::from_le_bytes(body[33..37].try_into().expect("4 bytes")) as usize;
        let total = VIEW_CERT_HEADER
            .checked_add(cert_len)
            .ok_or(ViewCertRefusal::Truncated)?;
        if body.len() < total {
            return Err(ViewCertRefusal::Truncated);
        }
        if body.len() > total {
            return Err(ViewCertRefusal::Trailing);
        }
        let kind = body[0];
        if !matches!(
            ReportCertKind::from_u8(kind),
            Some(ReportCertKind::VoteQc | ReportCertKind::CommitQc | ReportCertKind::Tc)
        ) {
            return Err(ViewCertRefusal::Kind);
        }
        Ok(Self {
            kind,
            changes_hash: B256::from_slice(&body[1..33]),
            cert: body[VIEW_CERT_HEADER..].to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIEW_CERT_HEADER + self.cert.len());
        out.push(self.kind);
        out.extend_from_slice(self.changes_hash.as_slice());
        out.extend_from_slice(&(self.cert.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.cert);
        out
    }
}

/// A received certificate in its native form, not yet verified: the node
/// hands it to the engine's gossip verification path.
#[derive(Clone, Debug)]
pub enum ViewCert {
    /// Kind 1 (`commit_domain` false) or kind 2 with its changes_hash.
    Qc {
        qc: Box<QuorumCertificate>,
        commit_domain: bool,
        changes_hash: B256,
    },
    /// Kind 3; `changes_hash` is the one of a Commit-domain HighQC.
    Tc {
        tc: Box<TimeoutCertificate>,
        changes_hash: B256,
    },
}

impl ViewCert {
    pub fn kind(&self) -> ReportCertKind {
        match self {
            Self::Qc {
                commit_domain: false,
                ..
            } => ReportCertKind::VoteQc,
            Self::Qc { .. } => ReportCertKind::CommitQc,
            Self::Tc { .. } => ReportCertKind::Tc,
        }
    }

    /// The certificate's own view.
    pub fn view(&self) -> u64 {
        match self {
            Self::Qc { qc, .. } => qc.view,
            Self::Tc { tc, .. } => tc.view,
        }
    }

    /// `enter(cert)` under the chain's rule.
    pub fn enter(&self, rule: EnterRule) -> u64 {
        rule.enter(self.kind(), self.view())
    }
}

fn refused(refusal: crate::view_report::ReportRefusal) -> ViewCertRefusal {
    match refusal {
        crate::view_report::ReportRefusal::VoidView(view) => ViewCertRefusal::VoidView(view),
        _ => ViewCertRefusal::CertDecode,
    }
}

/// Decodes a body's certificate canonically (R4: canonical encoding). The
/// aggregate, the domain and the quorum are checked by the engine.
pub fn decode_view_cert(body: &ViewCertBody) -> Result<ViewCert, ViewCertRefusal> {
    match ReportCertKind::from_u8(body.kind) {
        Some(ReportCertKind::VoteQc) => {
            if body.changes_hash != B256::ZERO {
                return Err(ViewCertRefusal::Changes);
            }
            let qc = canonical_qc(&body.cert).map_err(refused)?;
            let qc = native_qc(qc).map_err(|_| ViewCertRefusal::CertDecode)?;
            Ok(ViewCert::Qc {
                qc: Box::new(qc),
                commit_domain: false,
                changes_hash: B256::ZERO,
            })
        }
        Some(ReportCertKind::CommitQc) => {
            let qc = canonical_qc(&body.cert).map_err(refused)?;
            let qc = native_qc(qc).map_err(|_| ViewCertRefusal::CertDecode)?;
            Ok(ViewCert::Qc {
                qc: Box::new(qc),
                commit_domain: true,
                changes_hash: body.changes_hash,
            })
        }
        Some(ReportCertKind::Tc) => {
            let tc = canonical_tc(&body.cert).map_err(refused)?;
            let tc = timeout_certificate_from_h2(tc).map_err(|_| ViewCertRefusal::CertDecode)?;
            Ok(ViewCert::Tc {
                tc: Box::new(tc),
                changes_hash: body.changes_hash,
            })
        }
        Some(ReportCertKind::Jc) | None => Err(ViewCertRefusal::Kind),
    }
}

/// R4 on an H2-v4 chain (ruling A): the Commit domain is signed over the
/// zero changes_hash only, so a kind-2 QC or a kind-3 TC carried with a
/// non-zero changes_hash is refused (`changes_hash`) before any pairing,
/// whatever the TC's HighQC domain and whatever the aggregate, through the
/// one rule every Commit-domain path applies
/// (`n42_consensus::protocol::quorum::commit_changes_hash_admissible`).
/// Kind 1 with a non-zero hash is refused at decode.
pub fn require_v4_zero_changes_hash(
    identity: H2V4ChainIdentity,
    cert: &ViewCert,
) -> Result<(), ViewCertRefusal> {
    let carried = match cert {
        ViewCert::Qc { changes_hash, .. } | ViewCert::Tc { changes_hash, .. } => changes_hash,
    };
    if commit_changes_hash_admissible(ConsensusSigningProfile::H2V4(identity), carried) {
        Ok(())
    } else {
        Err(ViewCertRefusal::Changes)
    }
}

/// The certificate-level form of the R4 verification, through the very
/// functions the gossip path calls (`n42_consensus::protocol::quorum`):
/// after [`require_v4_zero_changes_hash`], kind 1 with
/// `verify_qc_with_profile` (Vote domain), kind 2 with
/// `verify_commit_qc_with_profile` (Commit domain; on H2-v4 its message
/// pins the changes_hash to zero), kind 3 with `verify_tc_with_profile` and
/// its HighQC (genesis, Vote or Commit domain, as the engine's embedded-QC
/// check). The node does not call it before the engine (the engine
/// verifies the certificate on its gossip path); the shared vectors check
/// it.
pub fn verify_view_cert(
    identity: H2V4ChainIdentity,
    set: &ValidatorSet,
    cert: &ViewCert,
) -> Result<(), ViewCertRefusal> {
    require_v4_zero_changes_hash(identity, cert)?;
    let profile = ConsensusSigningProfile::H2V4(identity);
    let genesis = |qc: &QuorumCertificate| {
        qc.view == 0 && qc.block_hash == B256::ZERO && qc.signers.not_any()
    };
    let vote = |qc: &QuorumCertificate| verify_qc_with_profile(qc, set, profile).is_ok();
    let commit = |qc: &QuorumCertificate| {
        qc.view > 0 && verify_commit_qc_with_profile(qc, set, &B256::ZERO, profile).is_ok()
    };
    let ok = match cert {
        ViewCert::Qc {
            qc,
            commit_domain: false,
            ..
        } => genesis(qc) || vote(qc),
        ViewCert::Qc { qc, .. } => commit(qc),
        ViewCert::Tc { tc, .. } => {
            let high = &tc.high_qc;
            (genesis(high) || vote(high) || commit(high))
                && verify_tc_with_profile(tc, set, profile).is_ok()
        }
    };
    if ok {
        Ok(())
    } else {
        Err(ViewCertRefusal::Signature)
    }
}

// ---------------------------------------------------------------- server

/// R2: the held certificate with the highest `enter()`; on a tie the QC
/// (it carries the block), then the higher view. JCs and certificates that
/// would not fit the body are skipped.
pub fn pick_view_cert(
    candidates: impl IntoIterator<Item = ReportCandidate>,
) -> Option<ReportCandidate> {
    candidates
        .into_iter()
        .filter(|candidate| {
            candidate.kind != ReportCertKind::Jc && candidate.cert.len() <= REPORT_MAX_TC
        })
        .max_by_key(|candidate| {
            let is_qc = matches!(
                candidate.kind,
                ReportCertKind::VoteQc | ReportCertKind::CommitQc
            );
            (candidate.enter, is_qc, candidate.view)
        })
}

/// R2: the answer to a request for `view`: the best certificate when it
/// enters above `view`, RESOURCE_UNAVAILABLE otherwise.
pub fn answer_view_cert(view: u64, best: Option<ReportCandidate>) -> ViewCertResponse {
    match best {
        Some(candidate) if candidate.enter > view => ViewCertResponse::Cert(ViewCertBody {
            kind: candidate.kind as u8,
            changes_hash: candidate.changes_hash,
            cert: candidate.cert,
        }),
        _ => ViewCertResponse::Unavailable,
    }
}

// ---------------------------------------------------------------- client

/// R3 limits on the client: per member, consecutive requests are at least
/// [`VIEW_CERT_CLIENT_INTERVAL`] apart, whatever the trigger. A request due
/// sooner is deferred to the earliest allowed instant (one pending request
/// per member), not dropped; [`Self::cancel_deferred`] drops the deferred
/// ones when the view changes. Entries older than the interval and not
/// deferred are pruned, so the maps hold only recently asked members.
#[derive(Debug)]
pub struct AskLimiter {
    interval: Duration,
    last: HashMap<PeerId, Instant>,
    deferred: std::collections::BTreeSet<PeerId>,
}

impl Default for AskLimiter {
    fn default() -> Self {
        Self::new(VIEW_CERT_CLIENT_INTERVAL)
    }
}

impl AskLimiter {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: HashMap::new(),
            deferred: std::collections::BTreeSet::new(),
        }
    }

    fn earliest(&self, peer: &PeerId) -> Option<Instant> {
        self.last.get(peer).map(|at| *at + self.interval)
    }

    /// A request to `peer` is due at `now`. True: send it now (recorded).
    /// False: it is deferred to [`Self::next_deferred`] (or already is).
    pub fn request(&mut self, peer: PeerId, now: Instant) -> bool {
        let interval = self.interval;
        let deferred = &self.deferred;
        self.last.retain(|peer, at| {
            deferred.contains(peer) || now.saturating_duration_since(*at) < interval
        });
        if self.deferred.contains(&peer) || self.earliest(&peer).is_some_and(|at| now < at) {
            self.deferred.insert(peer);
            return false;
        }
        self.last.insert(peer, now);
        true
    }

    /// When the earliest deferred request may be sent.
    pub fn next_deferred(&self) -> Option<Instant> {
        self.deferred
            .iter()
            .filter_map(|peer| self.earliest(peer))
            .min()
    }

    /// The deferred requests that may be sent at `now`, recorded as sent.
    pub fn take_deferred(&mut self, now: Instant) -> Vec<PeerId> {
        let ready: Vec<PeerId> = self
            .deferred
            .iter()
            .filter(|peer| self.earliest(peer).is_none_or(|at| at <= now))
            .copied()
            .collect();
        for peer in &ready {
            self.deferred.remove(peer);
            self.last.insert(*peer, now);
        }
        ready
    }

    /// A view change: the deferred requests are cancelled (R3). The send
    /// times stay, so the spacing holds across views.
    pub fn cancel_deferred(&mut self) -> usize {
        let cancelled = self.deferred.len();
        self.deferred.clear();
        cancelled
    }

    /// Members with a recent request or a deferred one.
    pub fn tracked(&self) -> usize {
        self.last.len()
    }

    /// Deferred requests.
    pub fn deferred(&self) -> usize {
        self.deferred.len()
    }
}

/// R3(b): the asks after one own Timeout(v), from `anchor` (the Timeout)
/// up to `bound` (the armed timeout of v).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AskSchedule {
    anchor: Instant,
    bound: Instant,
    /// Index of the next ask: 0-2 are the offsets, then one every period.
    next: u32,
}

impl AskSchedule {
    fn offset(step: u32) -> Duration {
        match VIEW_CERT_ASK_OFFSETS.get(step as usize) {
            Some(offset) => *offset,
            None => {
                let last = VIEW_CERT_ASK_OFFSETS[VIEW_CERT_ASK_OFFSETS.len() - 1];
                let extra = step - VIEW_CERT_ASK_OFFSETS.len() as u32 + 1;
                last + VIEW_CERT_ASK_PERIOD * extra
            }
        }
    }

    /// When the next ask is due, if before the bound.
    fn due_at(&self) -> Option<Instant> {
        let at = self.anchor + Self::offset(self.next);
        (at < self.bound).then_some(at)
    }
}

/// The client's triggers (R3) for one view, as a pure state machine. The
/// node feeds it the current view, its own Timeouts and connection-ups,
/// asks the members it is told to ask, and passes each request through an
/// [`AskLimiter`].
///
/// - (a) [`Self::arm_start`]: in the start view, after the AM42 Timeout,
///   each member is asked once as soon as its connection is up.
/// - (b) [`Self::on_own_timeout`]: after each own Timeout(v), asks at 1, 3
///   and 7 s, then every 8 s, all strictly before the armed timeout of v.
///   A later own Timeout(v) (the timer's repeat) re-anchors the schedule.
/// - Any view change cancels every pending ask ([`Self::sync_view`]).
#[derive(Debug, Default)]
pub struct ViewCertAsker {
    /// The view the state below belongs to.
    view: Option<u64>,
    /// (a): armed in the start view; the members already asked.
    start_armed: bool,
    start_asked: std::collections::HashSet<PeerId>,
    /// (a): unmapped peers asked in the start view (at most n).
    start_unmapped: usize,
    /// (b): the schedule after the last own Timeout(v).
    schedule: Option<AskSchedule>,
    /// Scheduled asks run (tests, logs).
    asks_run: u64,
}

impl ViewCertAsker {
    /// The node is in `view`: a different view cancels everything (R3, any
    /// path). Returns whether pending asks were cancelled.
    pub fn sync_view(&mut self, view: u64) -> bool {
        if self.view == Some(view) {
            return false;
        }
        let cancelled = self.start_armed || self.schedule.is_some();
        self.view = Some(view);
        self.start_armed = false;
        self.start_asked.clear();
        self.start_unmapped = 0;
        self.schedule = None;
        cancelled
    }

    /// (a): the AM42 start entry announced Timeout(view) and the node is
    /// still in its start view.
    pub fn arm_start(&mut self, view: u64) {
        self.sync_view(view);
        self.start_armed = true;
    }

    /// (a): `member`'s connection is up in `view`. True when it is to be
    /// asked now (once per peer in the start view).
    pub fn start_ask(&mut self, view: u64, member: PeerId) -> bool {
        self.sync_view(view);
        self.start_armed && self.start_asked.insert(member)
    }

    /// (a) for a connected peer not mapped to a member (rule draft 5): as
    /// [`Self::start_ask`], but at most `cap` (n) unmapped peers are asked
    /// under (a) in the start view.
    pub fn start_ask_unmapped(&mut self, view: u64, peer: PeerId, cap: usize) -> bool {
        self.sync_view(view);
        if !self.start_armed || self.start_asked.contains(&peer) || self.start_unmapped >= cap {
            return false;
        }
        self.start_asked.insert(peer);
        self.start_unmapped += 1;
        true
    }

    /// (b): the node sent its own Timeout(view) at `now`; `bound` is the
    /// armed timeout of `view`.
    pub fn on_own_timeout(&mut self, view: u64, now: Instant, bound: Instant) {
        self.sync_view(view);
        self.schedule = Some(AskSchedule {
            anchor: now,
            bound,
            next: 0,
        });
    }

    /// When the next scheduled ask (b) is due.
    pub fn next_due(&self) -> Option<Instant> {
        self.schedule.as_ref().and_then(AskSchedule::due_at)
    }

    /// (b): whether a scheduled ask is due in `view` at `now`. Consumes it:
    /// one ask per step; steps missed by a late timer collapse into this
    /// one. A view change cancels instead.
    pub fn take_due(&mut self, view: u64, now: Instant) -> bool {
        self.sync_view(view);
        let Some(schedule) = self.schedule.as_mut() else {
            return false;
        };
        let Some(at) = schedule.due_at() else {
            self.schedule = None;
            return false;
        };
        if now < at {
            return false;
        }
        while schedule
            .due_at()
            .is_some_and(|at| at <= now && schedule.next < u32::MAX)
        {
            schedule.next += 1;
        }
        self.asks_run += 1;
        true
    }

    /// The view the asker's state belongs to.
    pub fn view(&self) -> Option<u64> {
        self.view
    }

    /// Whether (a) or (b) is armed.
    pub fn is_armed(&self) -> bool {
        self.start_armed || self.schedule.is_some()
    }

    /// Scheduled asks run so far.
    pub fn asks_run(&self) -> u64 {
        self.asks_run
    }
}

// ---------------------------------------------------------------- codec

/// The request: the view the asker is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewCertRequest(pub u64);

/// A response: a certificate, or RESOURCE_UNAVAILABLE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewCertResponse {
    Cert(ViewCertBody),
    Unavailable,
}

/// The request body: `view u64 LE`.
pub fn encode_request_body(request: &ViewCertRequest) -> [u8; VIEW_CERT_REQUEST_LEN] {
    request.0.to_le_bytes()
}

/// Decodes a request body: exactly 8 bytes (more: over the cap; fewer:
/// truncated).
pub fn decode_request_body(body: &[u8]) -> Result<ViewCertRequest, ViewCertRefusal> {
    if body.len() > VIEW_CERT_REQUEST_LEN {
        return Err(ViewCertRefusal::Cap);
    }
    let bytes: [u8; VIEW_CERT_REQUEST_LEN] =
        body.try_into().map_err(|_| ViewCertRefusal::Truncated)?;
    Ok(ViewCertRequest(u64::from_le_bytes(bytes)))
}

/// Encodes a request: `varint(8) ‖ snappy-framed(view)`.
pub fn encode_request(request: &ViewCertRequest) -> io::Result<Vec<u8>> {
    encode_framed_payload(&encode_request_body(request), VIEW_CERT_REQUEST_LEN)
}

/// Encodes a response: `0x00 ‖ varint(len) ‖ snappy-framed(body)`, or
/// `0x03 0x00` (the code and an empty error message: varint 0, no snappy
/// frame), as the shared vectors have it.
pub fn encode_response(response: &ViewCertResponse) -> io::Result<Vec<u8>> {
    match response {
        ViewCertResponse::Cert(body) => {
            let framed = encode_framed_payload(&body.encode(), VIEW_CERT_CAP)?;
            let mut out = Vec::with_capacity(1 + framed.len());
            out.push(VIEW_CERT_SUCCESS);
            out.extend_from_slice(&framed);
            Ok(out)
        }
        ViewCertResponse::Unavailable => Ok(vec![VIEW_CERT_RESOURCE_UNAVAILABLE, 0x00]),
    }
}

/// Reads a request; a declared length other than 8 is refused before any
/// decompression.
pub async fn read_request<T>(io: &mut T) -> io::Result<ViewCertRequest>
where
    T: AsyncRead + Unpin + Send,
{
    let body = read_framed_payload_within(
        io,
        wire_cap(VIEW_CERT_REQUEST_LEN),
        VIEW_CERT_REQUEST_LEN,
        VIEW_CERT_REQUEST_LEN,
    )
    .await?;
    decode_request_body(&body)
        .map_err(|refusal| io::Error::new(io::ErrorKind::InvalidData, refusal.as_str()))
}

/// Reads a response. Code 0: a body whose declared length is checked
/// against [`VIEW_CERT_CAP`] before decompression and whose decoded length
/// must equal it, then decoded by [`ViewCertBody::decode`]. Code 3:
/// unavailable, decided on the code byte alone (what follows is not read).
/// Any other code is an error.
pub async fn read_response<T>(io: &mut T) -> io::Result<ViewCertResponse>
where
    T: AsyncRead + Unpin + Send,
{
    let mut code = [0u8; 1];
    io.read_exact(&mut code).await?;
    match code[0] {
        VIEW_CERT_SUCCESS => {
            let body = read_framed_payload_within(
                io,
                wire_cap(VIEW_CERT_CAP),
                VIEW_CERT_HEADER,
                VIEW_CERT_CAP,
            )
            .await?;
            let body = ViewCertBody::decode(&body)
                .map_err(|refusal| io::Error::new(io::ErrorKind::InvalidData, refusal.as_str()))?;
            Ok(ViewCertResponse::Cert(body))
        }
        VIEW_CERT_RESOURCE_UNAVAILABLE => Ok(ViewCertResponse::Unavailable),
        other => Err(io::Error::other(format!(
            "view_cert peer returned code {other}"
        ))),
    }
}

#[derive(Clone, Debug, Default)]
pub struct ViewCertCodec;

impl request_response::Codec for ViewCertCodec {
    type Protocol = StreamProtocol;
    type Request = ViewCertRequest;
    type Response = ViewCertResponse;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_request(io).await
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_response(io).await
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&encode_request(&request)?).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&encode_response(&response)?).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use n42_consensus::LeaderSchedule;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn tenure8() -> EnterRule {
        EnterRule {
            schedule: LeaderSchedule {
                tenure: 8,
                rotate_on_timeout_from: Some(0),
            },
            epoch_length: 200,
        }
    }

    fn candidate(kind: ReportCertKind, view: u64) -> ReportCandidate {
        ReportCandidate {
            kind,
            view,
            enter: tenure8().enter(kind, view),
            changes_hash: B256::ZERO,
            cert: vec![kind as u8, view as u8],
        }
    }

    #[test]
    fn caps_and_body_round_trip() {
        assert_eq!(VIEW_CERT_CAP, 1329);
        let body = ViewCertBody {
            kind: 3,
            changes_hash: B256::ZERO,
            cert: vec![7; REPORT_MAX_TC],
        };
        let bytes = body.encode();
        assert_eq!(bytes.len(), VIEW_CERT_CAP);
        assert_eq!(ViewCertBody::decode(&bytes).unwrap(), body);
        let mut over = bytes.clone();
        over.push(0);
        assert_eq!(ViewCertBody::decode(&over), Err(ViewCertRefusal::Cap));
        assert_eq!(
            ViewCertBody::decode(&bytes[..36]),
            Err(ViewCertRefusal::Truncated)
        );
        // A response body over the cap is not even encoded.
        let too_big = ViewCertResponse::Cert(ViewCertBody {
            kind: 3,
            changes_hash: B256::ZERO,
            cert: vec![7; REPORT_MAX_TC + 1],
        });
        assert!(encode_response(&too_big).is_err());
        // Requests: exactly 8 bytes.
        assert_eq!(decode_request_body(&[0; 9]), Err(ViewCertRefusal::Cap));
        assert_eq!(
            decode_request_body(&[0; 7]),
            Err(ViewCertRefusal::Truncated)
        );
        let wire = encode_request(&ViewCertRequest(200)).unwrap();
        assert_eq!(
            block_on(read_request(&mut futures::io::Cursor::new(wire))).unwrap(),
            ViewCertRequest(200)
        );
        // A response declaring more than the cap is refused before any
        // decompression; the unavailable reply is `0x03 0x00`.
        assert!(
            block_on(read_response(&mut futures::io::Cursor::new(vec![
                0x00, 0xb2, 0x0a
            ])))
            .is_err()
        );
        assert_eq!(
            encode_response(&ViewCertResponse::Unavailable).unwrap(),
            vec![0x03, 0x00]
        );
        assert!(block_on(read_response(&mut futures::io::Cursor::new(vec![0x01]))).is_err());
    }

    #[test]
    fn r2_ranks_by_enter_with_the_qc_winning_a_tie() {
        // TC(9) enters 16 and outranks QC(12) (enters 13).
        let held = [
            candidate(ReportCertKind::VoteQc, 12),
            candidate(ReportCertKind::Tc, 9),
        ];
        let best = pick_view_cert(held.clone()).unwrap();
        assert_eq!((best.kind, best.view), (ReportCertKind::Tc, 9));
        // QC(15) and TC(9) both enter 16: the QC.
        let held = [
            candidate(ReportCertKind::Tc, 9),
            candidate(ReportCertKind::CommitQc, 15),
        ];
        let best = pick_view_cert(held.clone()).unwrap();
        assert_eq!((best.kind, best.view), (ReportCertKind::CommitQc, 15));
        // Answered only when it enters above the asked view.
        assert!(matches!(
            answer_view_cert(15, Some(best.clone())),
            ViewCertResponse::Cert(_)
        ));
        assert_eq!(
            answer_view_cert(16, Some(best)),
            ViewCertResponse::Unavailable
        );
        assert_eq!(answer_view_cert(0, None), ViewCertResponse::Unavailable);
        // A JC is never offered.
        let jc = ReportCandidate {
            kind: ReportCertKind::Jc,
            view: 50,
            enter: 51,
            changes_hash: B256::ZERO,
            cert: vec![4],
        };
        let best = pick_view_cert([jc, candidate(ReportCertKind::VoteQc, 3)]).unwrap();
        assert_eq!(best.kind, ReportCertKind::VoteQc);
    }

    #[test]
    fn r3b_schedule_is_1_3_7_then_every_8_bounded_by_the_armed_timeout() {
        let t0 = Instant::now();
        let mut asker = ViewCertAsker::default();
        asker.on_own_timeout(10, t0, t0 + secs(60));
        let mut fired = Vec::new();
        for s in 0..=70 {
            let now = t0 + secs(s);
            if asker.take_due(10, now) {
                fired.push(s);
            }
        }
        assert_eq!(fired, vec![1, 3, 7, 15, 23, 31, 39, 47, 55]);
        assert_eq!(asker.next_due(), None, "nothing at or after the bound");
        // A short armed timeout bounds the schedule.
        let mut asker = ViewCertAsker::default();
        asker.on_own_timeout(10, t0, t0 + secs(5));
        let fired: Vec<u64> = (0..=10)
            .filter(|s| asker.take_due(10, t0 + secs(*s)))
            .collect();
        assert_eq!(fired, vec![1, 3]);
        // A late timer collapses missed steps into one ask.
        let mut asker = ViewCertAsker::default();
        asker.on_own_timeout(10, t0, t0 + secs(60));
        assert!(asker.take_due(10, t0 + secs(8)));
        assert!(!asker.take_due(10, t0 + secs(8)));
        assert_eq!(asker.next_due(), Some(t0 + secs(15)));
    }

    #[test]
    fn r3_any_view_change_cancels_every_pending_ask() {
        let t0 = Instant::now();
        let peer = PeerId::random();
        let mut asker = ViewCertAsker::default();
        asker.arm_start(10);
        asker.on_own_timeout(10, t0, t0 + secs(60));
        assert!(asker.is_armed());
        assert!(asker.sync_view(16), "a view change cancels");
        assert!(!asker.is_armed());
        assert_eq!(asker.next_due(), None);
        assert!(!asker.take_due(16, t0 + secs(1)));
        assert!(!asker.start_ask(16, peer), "(a) belongs to the start view");
        // A scheduled ask for an old view is dropped when the view moved.
        asker.on_own_timeout(16, t0, t0 + secs(60));
        assert!(!asker.take_due(17, t0 + secs(1)));
        assert!(!asker.is_armed());
    }

    #[test]
    fn r3a_asks_each_member_once_in_the_start_view() {
        let (a, b) = (PeerId::random(), PeerId::random());
        let mut asker = ViewCertAsker::default();
        assert!(!asker.start_ask(10, a), "not armed before the AM42 Timeout");
        asker.arm_start(10);
        assert!(asker.start_ask(10, a));
        assert!(!asker.start_ask(10, a), "one ask per member");
        assert!(asker.start_ask(10, b));
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn client_limiter_spaces_requests_per_member_and_defers_not_drops() {
        let t0 = Instant::now();
        let (a, b) = (PeerId::random(), PeerId::random());
        let mut limiter = AskLimiter::default();
        assert!(limiter.request(a, t0));
        // Too soon: deferred to t0 + 1.05 s, not dropped; a repeat is the
        // same pending request.
        assert!(!limiter.request(a, t0 + ms(999)));
        assert!(!limiter.request(a, t0 + ms(1_000)));
        assert_eq!(limiter.deferred(), 1);
        assert!(limiter.request(b, t0 + ms(10)), "per member");
        assert_eq!(limiter.next_deferred(), Some(t0 + ms(1_050)));
        assert!(limiter.take_deferred(t0 + ms(1_049)).is_empty());
        assert_eq!(limiter.take_deferred(t0 + ms(1_050)), vec![a]);
        assert_eq!(limiter.deferred(), 0);
        // The deferred send counts: the next one is 1.05 s after it.
        assert!(!limiter.request(a, t0 + ms(2_000)));
        assert!(limiter.cancel_deferred() == 1, "a view change cancels");
        assert_eq!(limiter.next_deferred(), None);
        assert!(limiter.request(a, t0 + ms(2_100)));
        // Old entries are pruned: the map stays bounded.
        assert!(limiter.request(b, t0 + secs(5)));
        assert_eq!(limiter.tracked(), 1);
    }

    /// rs review point 1: an (a) ask at t = 0 and a (b) ask due at t = 0.6
    /// s: the (b) ask goes out at t >= 1.05 s, not dropped and not early.
    #[test]
    fn r3_a_ask_then_b_ask_due_at_0_6_s_is_delayed_to_1_05_s() {
        let t0 = Instant::now();
        let a = PeerId::random();
        let mut asker = ViewCertAsker::default();
        let mut limiter = AskLimiter::default();
        asker.arm_start(10);
        assert!(asker.start_ask(10, a));
        assert!(limiter.request(a, t0), "(a) at t = 0");
        // The own Timeout was 0.4 s before: the first (b) step is at 0.6 s.
        asker.on_own_timeout(10, t0 - ms(400), t0 + secs(60));
        assert_eq!(asker.next_due(), Some(t0 + ms(600)));
        let mut sent_at = Vec::new();
        for step in (0..=2_000).step_by(10) {
            let now = t0 + ms(step);
            if asker.take_due(10, now) && limiter.request(a, now) {
                sent_at.push(step);
            }
            if limiter.take_deferred(now).contains(&a) {
                sent_at.push(step);
            }
        }
        assert_eq!(sent_at, vec![1_050], "(b) delayed to 1.05 s, sent once");
    }

    #[test]
    fn client_limiter_bounds_a_view_to_one_request_per_member_per_step() {
        let t0 = Instant::now();
        let a = PeerId::random();
        // Over a 60 s view, (a) plus (b) give 10 requests a member: the (b)
        // step at 1 s is delayed to 1.05 s, never dropped.
        let mut asker = ViewCertAsker::default();
        let mut limiter = AskLimiter::default();
        asker.arm_start(10);
        let mut sent = Vec::new();
        if asker.start_ask(10, a) && limiter.request(a, t0) {
            sent.push(0);
        }
        asker.on_own_timeout(10, t0, t0 + secs(60));
        for step in (0..=60_000).step_by(10) {
            let now = t0 + ms(step);
            if asker.take_due(10, now) && limiter.request(a, now) {
                sent.push(step);
            }
            if limiter.take_deferred(now).contains(&a) {
                sent.push(step);
            }
        }
        assert_eq!(
            sent,
            vec![
                0, 1_050, 3_000, 7_000, 15_000, 23_000, 31_000, 39_000, 47_000, 55_000
            ]
        );
        assert!(sent.windows(2).all(|w| w[1] - w[0] >= 1_050));
    }

    #[test]
    fn r2_global_limit_is_2_n_minus_1_plus_8_per_second() {
        assert_eq!(view_cert_global_limit(4), 14);
        assert_eq!(view_cert_global_limit(7), 20);
        assert_eq!(view_cert_global_limit(1), 8);
        assert_eq!(view_cert_global_limit(0), 8);
        let t0 = Instant::now();
        let mut global = GlobalReplyLimiter::default();
        for i in 0..14 {
            let now = t0 + ms(i * 10);
            assert!(global.has_room(now, 14));
            global.record(now);
        }
        // The fifteenth within the second is over the limit; a refused
        // request is not charged.
        assert!(!global.has_room(t0 + ms(500), 14));
        assert!(!global.has_room(t0 + ms(999), 14));
        assert_eq!(global.in_window(), 14);
        // One second after the first, room again.
        assert!(global.has_room(t0 + ms(1_000), 14));
    }

    #[test]
    fn r3a_unmapped_peers_are_asked_at_most_n_per_start_view() {
        let mut asker = ViewCertAsker::default();
        asker.arm_start(10);
        let peers: Vec<PeerId> = (0..6).map(|_| PeerId::random()).collect();
        let asked = peers
            .iter()
            .filter(|peer| asker.start_ask_unmapped(10, **peer, 4))
            .count();
        assert_eq!(asked, 4);
        assert!(!asker.start_ask_unmapped(10, peers[0], 4), "once each");
        // A mapped member is still asked.
        assert!(asker.start_ask(10, PeerId::random()));
        // A new view resets (a)'s count with everything else.
        asker.arm_start(11);
        assert!(asker.start_ask_unmapped(11, peers[5], 4));
    }

    #[test]
    fn r2_gate_serves_any_peer_once_per_second_under_the_global_limit() {
        let t0 = Instant::now();
        let mut gate = ViewCertServeGate::<()>::default();
        // n = 4: G = 14. Fourteen distinct peers, none mapped to a member,
        // are each admitted; the fifteenth within the second is not.
        let peers: Vec<PeerId> = (0..16).map(|_| PeerId::random()).collect();
        for (i, peer) in peers.iter().take(14).enumerate() {
            assert!(
                gate.offer(*peer, false, (), t0 + ms(i as u64), 4).is_ok(),
                "peer {i}"
            );
        }
        assert_eq!(
            gate.offer(peers[14], false, (), t0 + ms(100), 4)
                .unwrap_err()
                .0,
            "global_limit"
        );
        // The per-peer limit is unchanged: an admitted peer waits 1 s.
        assert_eq!(
            gate.offer(peers[0], false, (), t0 + ms(999), 7)
                .unwrap_err()
                .0,
            "rate_limited"
        );
        // A larger set raises G (20 at n = 7): the refused peer now fits,
        // since a refusal charged nothing.
        assert!(gate.offer(peers[14], false, (), t0 + ms(200), 7).is_ok());
        // More than a second past the first fourteen, the window has moved.
        assert!(gate.offer(peers[0], false, (), t0 + ms(1_300), 4).is_ok());
        assert!(gate.offer(peers[15], false, (), t0 + ms(1_301), 4).is_ok());
    }

    #[test]
    fn r2_gate_map_bound_never_refuses_what_the_limits_admit() {
        // Far more distinct peers than the map holds, one per 1.1 s window
        // slice under G: every one is admitted (stale entries evicted).
        let t0 = Instant::now();
        let mut gate = ViewCertServeGate::<u64>::default();
        let cap = crate::view_report::ServeLimiter::MAX_STRANGERS as u64;
        let mut now = t0;
        for i in 0..(cap * 2) {
            if i % 10 == 0 {
                now += ms(1_100);
            }
            let id = gate
                .offer(PeerId::random(), false, i, now, 4)
                .expect("admitted");
            // Answered at once, as the node layer does.
            assert_eq!(gate.take(id), Some(i));
        }
        assert_eq!(gate.pending(), 0);
    }

    #[test]
    fn r2_draft6_members_are_never_starved_by_the_global_limit() {
        let t0 = Instant::now();
        let mut gate = ViewCertServeGate::<()>::default();
        // G = 14 unmapped peers saturate the global limit at n = 4.
        for i in 0..14u64 {
            assert!(
                gate.offer(PeerId::random(), false, (), t0 + ms(i), 4)
                    .is_ok()
            );
        }
        assert_eq!(gate.global_in_window(), 14, "unmapped replies are charged");
        // The fifteenth unmapped peer is still refused.
        assert_eq!(
            gate.offer(PeerId::random(), false, (), t0 + ms(20), 4)
                .unwrap_err()
                .0,
            "global_limit"
        );
        // A mapped member is served anyway and not charged.
        let member = PeerId::random();
        assert!(gate.offer(member, true, (), t0 + ms(30), 4).is_ok());
        assert_eq!(
            gate.global_in_window(),
            14,
            "member replies are not charged"
        );
        // The per-peer limit still holds for the member.
        assert_eq!(
            gate.offer(member, true, (), t0 + ms(500), 4).unwrap_err().0,
            "rate_limited"
        );
        assert!(gate.offer(member, true, (), t0 + ms(1_030), 4).is_ok());
        // Members never consume room: with three more members served, an
        // unmapped peer is admitted as soon as the first unmapped reply ages out.
        for _ in 0..3 {
            assert!(
                gate.offer(PeerId::random(), true, (), t0 + ms(40), 4)
                    .is_ok()
            );
        }
        assert!(
            gate.offer(PeerId::random(), false, (), t0 + ms(1_000), 4)
                .is_ok()
        );
    }

    #[test]
    fn r2_draft6_limiter_map_holds_g_plus_n() {
        for n in 1..=VIEW_CERT_MAX_SIZED_COMMITTEE {
            assert!(
                crate::view_report::ServeLimiter::MAX_STRANGERS >= view_cert_global_limit(n) + n,
                "n = {n}"
            );
        }
    }
}
