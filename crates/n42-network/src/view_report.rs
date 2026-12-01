//! V14-1: the signed view report (`/rpc/view_report/1/ssz_snappy`).
//!
//! A validator that starts without its consensus journal (AM43) asks every
//! member for its highest verified certificate, signed over a fresh nonce.
//! Once 2f+1 distinct other members of one round answered with a report that
//! passes checks 1-5, its vote floor is `W0 + 2`, W0 being the highest
//! certificate view among them.
//!
//! This module holds the wire (codec, body layout, caps), the requester's
//! checks, the responder's choice of certificate, and the requester's round
//! logic as a pure state machine. The node layer (consensus orchestrator)
//! drives it: it owns the engine, the key and the validator set.
//!
//! The body is not SSZ despite the protocol suffix: it is the fixed
//! little-endian layout of the v1.4 spec (n42-rs `docs/V14_SPEC.md`, V14-1).

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::time::{Duration, Instant};

use alloy_primitives::{B256, keccak256};
use futures::prelude::*;
use libp2p::{PeerId, StreamProtocol, request_response};
use n42_consensus::ValidatorSet;
use n42_consensus::protocol::quorum::{
    ConsensusSigningProfile, verify_h2_v4_commit_qc_with_changes, verify_qc_with_profile,
    verify_tc_with_profile,
};
use n42_primitives::BlsSignature;
use n42_primitives::consensus::{
    H2V4ChainIdentity, QuorumCertificate, TimeoutCertificate, h2_v4_view_report_signing_message,
};

use crate::gov5_rpc::{encode_framed_payload, read_framed_payload_within};
use crate::h2_bridge::{quorum_certificate_from_h2, timeout_certificate_from_h2};
use crate::h2_wire::{
    H2QuorumCertificate, H2TimeoutCertificate, decode_h2_qc, decode_h2_tc, encode_h2_qc,
    encode_h2_tc,
};

/// The protocol id. Framed exactly like `/rpc/status/1/ssz_snappy`.
pub const VIEW_REPORT_PROTOCOL: &str = "/rpc/view_report/1/ssz_snappy";
/// The request body: the round's nonce, exactly.
pub const VIEW_REPORT_REQUEST_LEN: usize = 32;
/// version, member, v_m, cert_kind, changes_hash, cert_len.
pub const REPORT_HEADER: usize = 1 + 4 + 8 + 1 + 32 + 4;
/// The header and the signature: every body but its certificate.
pub const REPORT_FIXED: usize = REPORT_HEADER + 96;
/// The response body cap: `REPORT_FIXED` + the largest certificate (a TC at
/// 4,096 validators, 1,292 bytes).
pub const REPORT_CAP: usize = 1438;
/// The only body version.
pub const REPORT_VERSION: u8 = 1;
/// A reply not complete within this is a no-reply (spec default, unmeasured).
pub const VIEW_REPORT_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// A new round every this long while incomplete (spec default, unmeasured).
pub const VIEW_REPORT_ROUND_INTERVAL: Duration = Duration::from_secs(2);
/// A responder answers a peer at most once per this long.
pub const VIEW_REPORT_SERVE_INTERVAL: Duration = Duration::from_secs(1);

/// Wire bytes a framed body of `decoded` bytes may take: the varint, the
/// stream identifier and chunk headers, and an incompressible body.
const fn wire_cap(decoded: usize) -> usize {
    decoded + decoded / 6 + 64
}

/// `cert_kind` of a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ReportCertKind {
    /// A QC in the Vote domain, also the genesis QC.
    VoteQc = 1,
    /// A QC in the Commit domain, with its changes_hash.
    CommitQc = 2,
    /// A TC; changes_hash is the one of a Commit-domain HighQC.
    Tc = 3,
}

impl ReportCertKind {
    pub fn from_u8(kind: u8) -> Option<Self> {
        match kind {
            1 => Some(Self::VoteQc),
            2 => Some(Self::CommitQc),
            3 => Some(Self::Tc),
            _ => None,
        }
    }
}

/// A decoded response body (check 1 only: nothing is verified yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewReport {
    pub member: u32,
    pub v_m: u64,
    /// Raw `cert_kind`; checked against [`ReportCertKind`] by [`check_report`].
    pub kind: u8,
    pub changes_hash: B256,
    pub cert: Vec<u8>,
    pub signature: [u8; 96],
}

impl ViewReport {
    /// Check 1: caps and layout, version 1, no trailing bytes.
    pub fn decode(body: &[u8]) -> Result<Self, ReportRefusal> {
        if body.len() > REPORT_CAP {
            return Err(ReportRefusal::Cap);
        }
        if body.len() < REPORT_FIXED {
            return Err(ReportRefusal::Truncated);
        }
        if body[0] != REPORT_VERSION {
            return Err(ReportRefusal::Version);
        }
        let cert_len = u32::from_le_bytes(body[46..50].try_into().expect("4 bytes")) as usize;
        let total = REPORT_FIXED + cert_len;
        if body.len() < total {
            return Err(ReportRefusal::Truncated);
        }
        if body.len() > total {
            return Err(ReportRefusal::Trailing);
        }
        Ok(Self {
            member: u32::from_le_bytes(body[1..5].try_into().expect("4 bytes")),
            v_m: u64::from_le_bytes(body[5..13].try_into().expect("8 bytes")),
            kind: body[13],
            changes_hash: B256::from_slice(&body[14..46]),
            cert: body[50..50 + cert_len].to_vec(),
            signature: body[50 + cert_len..].try_into().expect("96 bytes"),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(REPORT_FIXED + self.cert.len());
        out.push(REPORT_VERSION);
        out.extend_from_slice(&self.member.to_le_bytes());
        out.extend_from_slice(&self.v_m.to_le_bytes());
        out.push(self.kind);
        out.extend_from_slice(self.changes_hash.as_slice());
        out.extend_from_slice(&(self.cert.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.cert);
        out.extend_from_slice(&self.signature);
        out
    }

    /// `keccak256(cert_kind || changes_hash || cert)`.
    pub fn cert_digest(&self) -> B256 {
        cert_digest(self.kind, self.changes_hash, &self.cert)
    }

    /// The 130-byte signed preimage under `nonce`.
    pub fn preimage(&self, identity: H2V4ChainIdentity, nonce: B256) -> [u8; 130] {
        h2_v4_view_report_signing_message(identity, self.v_m, nonce, self.cert_digest())
    }
}

/// `keccak256(cert_kind || changes_hash || cert)`.
pub fn cert_digest(kind: u8, changes_hash: B256, cert: &[u8]) -> B256 {
    let mut input = Vec::with_capacity(1 + 32 + cert.len());
    input.push(kind);
    input.extend_from_slice(changes_hash.as_slice());
    input.extend_from_slice(cert);
    keccak256(input)
}

/// Why a reply does not count. [`Self::check`] is the spec's check number;
/// checks 1, 3 and 4 are provable faults of the responder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportRefusal {
    /// Check 1: above [`REPORT_CAP`].
    Cap,
    /// Check 1: shorter than its layout.
    Truncated,
    /// Check 1: version other than 1.
    Version,
    /// Check 1: bytes after the signature.
    Trailing,
    /// Check 1: cert_kind other than 1, 2 or 3.
    Kind,
    /// Check 2: m is not a member of the set.
    Member,
    /// Check 2: m is this node.
    OwnIndex,
    /// Check 3: the signature does not verify over this round's nonce.
    Signature,
    /// Check 4: kind 1 with a non-zero changes_hash.
    Changes,
    /// Check 4: the certificate does not decode canonically.
    CertDecode,
    /// Check 4, kinds 1-2: the QC aggregate does not verify in its domain
    /// (or a Commit QC of view 0).
    QcAggregate,
    /// Check 4, kind 3: `high_qc.view >= tc.view`, or the HighQC is not an
    /// admissible embedded QC.
    TcHighQc,
    /// Check 4, kind 3: the TC aggregate does not verify.
    TcAggregate,
    /// Check 5: `cert.view + 1 < v_m`.
    Bound,
}

impl ReportRefusal {
    /// The spec's check number (1-5).
    pub fn check(self) -> u8 {
        match self {
            Self::Cap | Self::Truncated | Self::Version | Self::Trailing | Self::Kind => 1,
            Self::Member | Self::OwnIndex => 2,
            Self::Signature => 3,
            Self::Changes
            | Self::CertDecode
            | Self::QcAggregate
            | Self::TcHighQc
            | Self::TcAggregate => 4,
            Self::Bound => 5,
        }
    }

    /// A failure of check 1, 3 or 4 counts against the peer with the weight
    /// of one gossip Reject; checks 2 and 5 are stale or misaddressed.
    pub fn penalized(self) -> bool {
        matches!(self.check(), 1 | 3 | 4)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cap => "cap",
            Self::Truncated => "truncated",
            Self::Version => "version",
            Self::Trailing => "trailing",
            Self::Kind => "kind",
            Self::Member => "member",
            Self::OwnIndex => "own index",
            Self::Signature => "signature",
            Self::Changes => "changes",
            Self::CertDecode => "cert decode",
            Self::QcAggregate => "QC aggregate",
            Self::TcHighQc => "TC HighQC",
            Self::TcAggregate => "TC aggregate",
            Self::Bound => "bound",
        }
    }
}

impl std::fmt::Display for ReportRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "check {}: {}", self.check(), self.as_str())
    }
}

/// The verified certificate of a counted report, in the native form.
#[derive(Clone, Debug)]
pub enum ReportCertificate {
    /// A Vote-domain QC (possibly the genesis QC) or a Commit-domain QC.
    Qc {
        qc: Box<QuorumCertificate>,
        commit_domain: bool,
    },
    Tc(Box<TimeoutCertificate>),
}

/// A reply that passed checks 1-5.
#[derive(Clone, Debug)]
pub struct CountedReport {
    pub member: u32,
    pub v_m: u64,
    pub cert_view: u64,
    pub certificate: ReportCertificate,
}

fn is_genesis_qc(qc: &H2QuorumCertificate) -> bool {
    qc.view == 0
        && qc.block_hash == B256::ZERO
        && qc.aggregate_signature.is_empty()
        && qc.signers_bitmap.is_empty()
}

/// Decodes a QC and requires the canonical encoding.
fn canonical_qc(bytes: &[u8]) -> Result<H2QuorumCertificate, ReportRefusal> {
    let qc = decode_h2_qc(bytes).map_err(|_| ReportRefusal::CertDecode)?;
    if encode_h2_qc(&qc).map_err(|_| ReportRefusal::CertDecode)? != bytes {
        return Err(ReportRefusal::CertDecode);
    }
    Ok(qc)
}

fn canonical_tc(bytes: &[u8]) -> Result<H2TimeoutCertificate, ReportRefusal> {
    let tc = decode_h2_tc(bytes).map_err(|_| ReportRefusal::CertDecode)?;
    if encode_h2_tc(&tc).map_err(|_| ReportRefusal::CertDecode)? != bytes {
        return Err(ReportRefusal::CertDecode);
    }
    Ok(tc)
}

fn native_qc(qc: H2QuorumCertificate) -> Result<QuorumCertificate, ReportRefusal> {
    quorum_certificate_from_h2(qc).map_err(|_| ReportRefusal::CertDecode)
}

/// A HighQC embedded in a TC: genesis, Vote (changes_hash zero) or Commit
/// with the carried changes_hash. Returns the native QC and its domain.
fn admissible_high_qc(
    high: &H2QuorumCertificate,
    native: &QuorumCertificate,
    set: &ValidatorSet,
    profile: ConsensusSigningProfile,
    changes: B256,
) -> bool {
    if is_genesis_qc(high) {
        return true;
    }
    if changes == B256::ZERO && verify_qc_with_profile(native, set, profile).is_ok() {
        return true;
    }
    let ConsensusSigningProfile::H2V4(identity) = profile else {
        return false;
    };
    native.view > 0 && verify_h2_v4_commit_qc_with_changes(native, set, identity, &changes).is_ok()
}

/// The requester's checks 1-5 of a reply to the round of `nonce`.
///
/// `set` is the validator set (Profile 1: the genesis set); `own_index` is
/// this node's member index (`None` when it holds none). Certificates are
/// checked through the engine's verification (`n42_consensus::protocol::
/// quorum`), which also applies V14-3's cache of failed aggregate checks.
pub fn check_report(
    identity: H2V4ChainIdentity,
    set: &ValidatorSet,
    own_index: Option<u32>,
    nonce: B256,
    body: &[u8],
) -> Result<CountedReport, ReportRefusal> {
    let report = ViewReport::decode(body)?;
    let kind = ReportCertKind::from_u8(report.kind).ok_or(ReportRefusal::Kind)?;
    // Check 2: a member of the set, and not this node.
    let key = set
        .get_public_key(report.member)
        .map_err(|_| ReportRefusal::Member)?;
    if own_index == Some(report.member) {
        return Err(ReportRefusal::OwnIndex);
    }
    // Check 3: m's signature over this round's nonce.
    let signature =
        BlsSignature::from_bytes(&report.signature).map_err(|_| ReportRefusal::Signature)?;
    key.verify_h2_v4_prevalidated(&report.preimage(identity, nonce), &signature)
        .map_err(|_| ReportRefusal::Signature)?;
    // Check 4: the certificate, canonical and verified in its domain.
    let profile = ConsensusSigningProfile::H2V4(identity);
    let (cert_view, certificate) = match kind {
        ReportCertKind::VoteQc => {
            if report.changes_hash != B256::ZERO {
                return Err(ReportRefusal::Changes);
            }
            let wire = canonical_qc(&report.cert)?;
            let genesis = is_genesis_qc(&wire);
            let qc = native_qc(wire)?;
            if !genesis && verify_qc_with_profile(&qc, set, profile).is_err() {
                return Err(ReportRefusal::QcAggregate);
            }
            (
                qc.view,
                ReportCertificate::Qc {
                    qc: Box::new(qc),
                    commit_domain: false,
                },
            )
        }
        ReportCertKind::CommitQc => {
            let qc = native_qc(canonical_qc(&report.cert)?)?;
            if qc.view == 0
                || verify_h2_v4_commit_qc_with_changes(&qc, set, identity, &report.changes_hash)
                    .is_err()
            {
                return Err(ReportRefusal::QcAggregate);
            }
            (
                qc.view,
                ReportCertificate::Qc {
                    qc: Box::new(qc),
                    commit_domain: true,
                },
            )
        }
        ReportCertKind::Tc => {
            let wire = canonical_tc(&report.cert)?;
            let high_wire = wire.high_qc.clone();
            let tc = timeout_certificate_from_h2(wire).map_err(|_| ReportRefusal::CertDecode)?;
            if tc.high_qc.view >= tc.view
                || !admissible_high_qc(&high_wire, &tc.high_qc, set, profile, report.changes_hash)
            {
                return Err(ReportRefusal::TcHighQc);
            }
            if verify_tc_with_profile(&tc, set, profile).is_err() {
                return Err(ReportRefusal::TcAggregate);
            }
            (tc.view, ReportCertificate::Tc(Box::new(tc)))
        }
    };
    // Check 5: cert.view + 1 >= v_m, written so it cannot underflow.
    if cert_view.saturating_add(1) < report.v_m {
        return Err(ReportRefusal::Bound);
    }
    Ok(CountedReport {
        member: report.member,
        v_m: report.v_m,
        cert_view,
        certificate,
    })
}

// ---------------------------------------------------------------- responder

/// A certificate the responder holds and has verified, in wire form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportCandidate {
    pub kind: ReportCertKind,
    pub view: u64,
    pub changes_hash: B256,
    pub cert: Vec<u8>,
}

impl ReportCandidate {
    /// A QC in its domain (`changes_hash` zero for the Vote domain).
    pub fn qc(qc: &H2QuorumCertificate, commit_domain: bool, changes_hash: B256) -> Option<Self> {
        Some(Self {
            kind: if commit_domain {
                ReportCertKind::CommitQc
            } else {
                ReportCertKind::VoteQc
            },
            view: qc.view,
            changes_hash: if commit_domain {
                changes_hash
            } else {
                B256::ZERO
            },
            cert: encode_h2_qc(qc).ok()?,
        })
    }

    /// A TC; `changes_hash` is the one of a Commit-domain HighQC (zero for a
    /// Vote-domain or genesis HighQC, and on Profile 1). A TC whose HighQC
    /// is not below it is not offered: the requester refuses it.
    pub fn tc(tc: &H2TimeoutCertificate, changes_hash: B256) -> Option<Self> {
        if tc.high_qc.view >= tc.view {
            return None;
        }
        Some(Self {
            kind: ReportCertKind::Tc,
            view: tc.view,
            changes_hash,
            cert: encode_h2_tc(tc).ok()?,
        })
    }
}

/// The highest-view certificate; on a tie the QC (one aggregate check fewer
/// for the requester). Certificates that would not fit the body are skipped.
pub fn pick_report_certificate(
    candidates: impl IntoIterator<Item = ReportCandidate>,
) -> Option<ReportCandidate> {
    candidates
        .into_iter()
        .filter(|candidate| REPORT_FIXED + candidate.cert.len() <= REPORT_CAP)
        .max_by_key(|candidate| (candidate.view, candidate.kind != ReportCertKind::Tc))
}

/// `v_m = min(current view, cert.view + 1)`.
pub fn report_v_m(current_view: u64, cert_view: u64) -> u64 {
    current_view.min(cert_view.saturating_add(1))
}

/// Builds the response body for `nonce`: `sign` signs the 130-byte preimage
/// with the member's consensus key (`ConsensusEngine::sign_view_report`
/// takes `v_m`, the nonce and the certificate digest).
pub fn build_report(
    member: u32,
    current_view: u64,
    certificate: ReportCandidate,
    nonce: B256,
    sign: impl FnOnce(u64, B256, B256) -> Option<BlsSignature>,
) -> Option<Vec<u8>> {
    let v_m = report_v_m(current_view, certificate.view);
    let kind = certificate.kind as u8;
    let digest = cert_digest(kind, certificate.changes_hash, &certificate.cert);
    let signature = sign(v_m, nonce, digest)?;
    let body = ViewReport {
        member,
        v_m,
        kind,
        changes_hash: certificate.changes_hash,
        cert: certificate.cert,
        signature: signature.to_bytes(),
    }
    .encode();
    (body.len() <= REPORT_CAP).then_some(body)
}

/// Per-peer rate limit of the responder: one reply per peer per interval;
/// excess requests get no reply.
#[derive(Debug)]
pub struct ServeLimiter {
    interval: Duration,
    last: HashMap<PeerId, Instant>,
}

impl Default for ServeLimiter {
    fn default() -> Self {
        Self::new(VIEW_REPORT_SERVE_INTERVAL)
    }
}

impl ServeLimiter {
    /// Peers remembered at most; older entries are dropped (they are past
    /// their interval anyway once this many peers asked in between).
    const MAX_PEERS: usize = 4096;

    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: HashMap::new(),
        }
    }

    /// Whether `peer` may be answered at `now`; records the answer if so.
    pub fn admit(&mut self, peer: PeerId, now: Instant) -> bool {
        if let Some(last) = self.last.get(&peer)
            && now.saturating_duration_since(*last) < self.interval
        {
            return false;
        }
        if self.last.len() >= Self::MAX_PEERS {
            let interval = self.interval;
            self.last
                .retain(|_, last| now.saturating_duration_since(*last) < interval);
        }
        self.last.insert(peer, now);
        true
    }
}

// ---------------------------------------------------------------- requester

/// The outcome of a completed round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewReportFloor {
    /// The highest `cert.view` among the counted replies.
    pub w0: u64,
    /// `W0 + 2`, also for a genesis-only W0 (floor 2).
    pub floor: u64,
    /// Distinct other members counted in the round.
    pub members: usize,
}

/// What [`ViewReportRounds::record`] did with a counted reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Not the current round's nonce (an older round, or no round).
    Stale,
    /// This node or no member: never counted.
    NotCounted,
    /// Counted; `count` distinct members so far in this round.
    Counted { count: usize },
    /// Counted, and the round reached 2f+1: the floor.
    Completed(ViewReportFloor),
    /// A floor was already taken; nothing changes it.
    AlreadyComplete,
}

#[derive(Debug)]
struct Round {
    nonce: B256,
    started: Instant,
    /// member -> highest counted cert view in this round.
    counted: BTreeMap<u32, u64>,
}

/// The requester's rounds (no network): one nonce per round, replies counted
/// per distinct other member of that round only, W0 from the first round
/// that reaches 2f+1, after which the result is final.
#[derive(Debug)]
pub struct ViewReportRounds {
    own_index: u32,
    validator_count: u32,
    needed: usize,
    round_interval: Duration,
    round: Option<Round>,
    rounds_started: u64,
    outcome: Option<ViewReportFloor>,
}

impl ViewReportRounds {
    /// `needed` is 2f+1 distinct other members.
    pub fn new(own_index: u32, validator_count: u32, fault_tolerance: u32) -> Self {
        Self::with_interval(
            own_index,
            validator_count,
            fault_tolerance,
            VIEW_REPORT_ROUND_INTERVAL,
        )
    }

    pub fn with_interval(
        own_index: u32,
        validator_count: u32,
        fault_tolerance: u32,
        round_interval: Duration,
    ) -> Self {
        Self {
            own_index,
            validator_count,
            needed: 2 * fault_tolerance as usize + 1,
            round_interval,
            round: None,
            rounds_started: 0,
            outcome: None,
        }
    }

    /// 2f+1.
    pub fn needed(&self) -> usize {
        self.needed
    }

    pub fn outcome(&self) -> Option<ViewReportFloor> {
        self.outcome
    }

    pub fn rounds_started(&self) -> u64 {
        self.rounds_started
    }

    pub fn current_nonce(&self) -> Option<B256> {
        self.round.as_ref().map(|round| round.nonce)
    }

    /// When the next round is due: now when none ran yet, `None` once a
    /// floor was taken.
    pub fn next_round_at(&self, now: Instant) -> Option<Instant> {
        if self.outcome.is_some() {
            return None;
        }
        Some(
            self.round
                .as_ref()
                .map_or(now, |round| round.started + self.round_interval),
        )
    }

    /// Starts a round with `nonce` (drawn from a CSPRNG by the caller, see
    /// [`fresh_nonce`]); the previous round is discarded. Returns the
    /// members to ask (all but this node), or `None` once complete.
    pub fn start_round(&mut self, nonce: B256, now: Instant) -> Option<Vec<u32>> {
        if self.outcome.is_some() {
            return None;
        }
        self.round = Some(Round {
            nonce,
            started: now,
            counted: BTreeMap::new(),
        });
        self.rounds_started += 1;
        Some(
            (0..self.validator_count)
                .filter(|member| *member != self.own_index)
                .collect(),
        )
    }

    /// Records a reply that passed checks 1-5 under `nonce`, the nonce of
    /// the request it answers.
    pub fn record(&mut self, nonce: B256, member: u32, cert_view: u64) -> RecordOutcome {
        if self.outcome.is_some() {
            return RecordOutcome::AlreadyComplete;
        }
        let Some(round) = self.round.as_mut().filter(|round| round.nonce == nonce) else {
            return RecordOutcome::Stale;
        };
        if member == self.own_index || member >= self.validator_count {
            return RecordOutcome::NotCounted;
        }
        let held = round.counted.entry(member).or_insert(cert_view);
        *held = (*held).max(cert_view);
        let count = round.counted.len();
        if count < self.needed {
            return RecordOutcome::Counted { count };
        }
        let w0 = round.counted.values().copied().max().unwrap_or(0);
        let floor = ViewReportFloor {
            w0,
            floor: w0.saturating_add(2),
            members: count,
        };
        self.outcome = Some(floor);
        self.round = None;
        RecordOutcome::Completed(floor)
    }

    /// The floor could not be applied (the journal write failed): forget it
    /// and collect again.
    pub fn reset(&mut self) {
        self.outcome = None;
        self.round = None;
    }
}

/// A fresh 32-byte nonce from the thread CSPRNG.
pub fn fresh_nonce() -> B256 {
    B256::from(rand::random::<[u8; 32]>())
}

/// The log line of a taken floor; the text is shared with the other clients.
pub fn floor_log_line(floor: &ViewReportFloor) -> String {
    format!(
        "journal missing, vote floor {} (W0 from {} members)",
        floor.floor, floor.members
    )
}

// ---------------------------------------------------------------- codec

/// The request: the round's nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewReportRequest(pub B256);

/// The response body, capped but otherwise unchecked: the requester runs
/// [`check_report`] on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewReportResponse(pub Vec<u8>);

/// Encodes a request: `varint(32) || snappy-framed(nonce)`.
pub fn encode_request(request: &ViewReportRequest) -> io::Result<Vec<u8>> {
    encode_framed_payload(request.0.as_slice(), VIEW_REPORT_REQUEST_LEN)
}

/// Encodes a response: `0x00 || varint(len) || snappy-framed(body)`.
pub fn encode_response(response: &ViewReportResponse) -> io::Result<Vec<u8>> {
    let framed = encode_framed_payload(&response.0, REPORT_CAP)?;
    let mut out = Vec::with_capacity(1 + framed.len());
    out.push(0);
    out.extend_from_slice(&framed);
    Ok(out)
}

/// Reads a request; a declared length other than 32 is refused before any
/// decompression.
pub async fn read_request<T>(io: &mut T) -> io::Result<ViewReportRequest>
where
    T: AsyncRead + Unpin + Send,
{
    let body = read_framed_payload_within(
        io,
        wire_cap(VIEW_REPORT_REQUEST_LEN),
        VIEW_REPORT_REQUEST_LEN,
        VIEW_REPORT_REQUEST_LEN,
    )
    .await?;
    Ok(ViewReportRequest(B256::from_slice(&body)))
}

/// Reads a response; a code other than 0, or a declared length above
/// [`REPORT_CAP`], is refused before any decompression.
pub async fn read_response<T>(io: &mut T) -> io::Result<ViewReportResponse>
where
    T: AsyncRead + Unpin + Send,
{
    let mut code = [0u8; 1];
    io.read_exact(&mut code).await?;
    if code[0] != 0 {
        return Err(io::Error::other(format!(
            "view_report peer returned code {}",
            code[0]
        )));
    }
    let body = read_framed_payload_within(io, wire_cap(REPORT_CAP), 0, REPORT_CAP).await?;
    Ok(ViewReportResponse(body))
}

#[derive(Clone, Debug, Default)]
pub struct ViewReportCodec;

impl request_response::Codec for ViewReportCodec {
    type Protocol = StreamProtocol;
    type Request = ViewReportRequest;
    type Response = ViewReportResponse;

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
    use crate::gov5_rpc::encode_uvarint;
    use crate::h2_bridge::{quorum_certificate_to_h2, timeout_certificate_to_h2};
    use bitvec::prelude::{BitVec, Msb0};
    use futures::executor::block_on;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::bls::AggregateSignature;
    use n42_primitives::consensus::{
        h2_v4_commit_signing_message, h2_v4_timeout_signing_message, h2_v4_vote_signing_message,
    };
    use n42_primitives::{BlsPublicKey, BlsSecretKey};

    fn identity() -> H2V4ChainIdentity {
        H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: keccak256(b"view-report-test-genesis"),
        }
    }

    fn secret(i: u32) -> BlsSecretKey {
        let mut ikm = b"view-report-test-key".to_vec();
        ikm.extend_from_slice(&i.to_le_bytes());
        BlsSecretKey::key_gen(&keccak256(&ikm).0).unwrap()
    }

    /// n = 4, f = 1.
    fn set() -> ValidatorSet {
        let infos: Vec<ValidatorInfo> = (0..4)
            .map(|i| ValidatorInfo {
                address: Default::default(),
                bls_public_key: secret(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&infos, 1)
    }

    fn bits(signers: &[usize]) -> BitVec<u8, Msb0> {
        (0..4).map(|i| signers.contains(&i)).collect()
    }

    fn aggregate(message: &[u8], signers: &[usize]) -> BlsSignature {
        let signatures: Vec<BlsSignature> = signers
            .iter()
            .map(|&i| secret(i as u32).sign_h2_v4(message))
            .collect();
        let refs: Vec<&BlsSignature> = signatures.iter().collect();
        AggregateSignature::aggregate(&refs).unwrap()
    }

    fn vote_qc(view: u64) -> QuorumCertificate {
        let block = keccak256(view.to_le_bytes());
        QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: aggregate(
                &h2_v4_vote_signing_message(identity(), view, block),
                &[0, 1, 2],
            ),
            signers: bits(&[0, 1, 2]),
        }
    }

    fn commit_qc(view: u64) -> QuorumCertificate {
        let block = keccak256(view.to_le_bytes());
        QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: aggregate(
                &h2_v4_commit_signing_message(identity(), view, block, B256::ZERO),
                &[1, 2, 3],
            ),
            signers: bits(&[1, 2, 3]),
        }
    }

    fn tc(view: u64, high_qc: QuorumCertificate) -> TimeoutCertificate {
        TimeoutCertificate {
            view,
            aggregate_signature: aggregate(
                &h2_v4_timeout_signing_message(identity(), view),
                &[0, 2, 3],
            ),
            signers: bits(&[0, 2, 3]),
            high_qc,
        }
    }

    fn qc_candidate(qc: &QuorumCertificate, commit: bool) -> ReportCandidate {
        ReportCandidate::qc(&quorum_certificate_to_h2(qc).unwrap(), commit, B256::ZERO).unwrap()
    }

    fn tc_candidate(tc: &TimeoutCertificate) -> ReportCandidate {
        ReportCandidate::tc(&timeout_certificate_to_h2(tc).unwrap(), B256::ZERO).unwrap()
    }

    fn signer(member: u32) -> impl FnOnce(u64, B256, B256) -> Option<BlsSignature> {
        move |v_m, nonce, digest| {
            Some(
                secret(member).sign_h2_v4(&h2_v4_view_report_signing_message(
                    identity(),
                    v_m,
                    nonce,
                    digest,
                )),
            )
        }
    }

    fn report(member: u32, view: u64, candidate: ReportCandidate, nonce: B256) -> Vec<u8> {
        build_report(member, view, candidate, nonce, signer(member)).unwrap()
    }

    // ------------------------------------------------------------ responder

    #[test]
    fn responder_body_is_accepted_for_every_kind() {
        let set = set();
        let nonce = fresh_nonce();
        let genesis = qc_candidate(&QuorumCertificate::genesis(), false);
        assert_eq!(genesis.cert.len(), 52);
        let cases = [
            (qc_candidate(&vote_qc(40), false), 40),
            (qc_candidate(&commit_qc(41), true), 41),
            (tc_candidate(&tc(42, vote_qc(40))), 42),
            (tc_candidate(&tc(3, QuorumCertificate::genesis())), 3),
            (genesis, 0),
        ];
        for (candidate, view) in cases {
            let kind = candidate.kind;
            let body = report(2, 100, candidate, nonce);
            let counted = check_report(identity(), &set, Some(0), nonce, &body)
                .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
            assert_eq!((counted.member, counted.cert_view), (2, view));
            assert_eq!(counted.v_m, view + 1);
            // Another round's nonce: the signature no longer verifies.
            assert_eq!(
                check_report(identity(), &set, Some(0), fresh_nonce(), &body).unwrap_err(),
                ReportRefusal::Signature
            );
        }
    }

    #[test]
    fn responder_picks_the_qc_on_a_tie_and_the_highest_view() {
        let qc = qc_candidate(&vote_qc(40), false);
        let tc40 = tc_candidate(&tc(40, vote_qc(39)));
        let tc41 = tc_candidate(&tc(41, vote_qc(39)));
        assert_eq!(
            pick_report_certificate([tc40.clone(), qc.clone()]).unwrap(),
            qc
        );
        assert_eq!(
            pick_report_certificate([qc.clone(), tc40.clone()]).unwrap(),
            qc
        );
        assert_eq!(
            pick_report_certificate([qc.clone(), tc41.clone()]).unwrap(),
            tc41
        );
        // Only the genesis QC: it is sent.
        let genesis = qc_candidate(&QuorumCertificate::genesis(), false);
        assert_eq!(pick_report_certificate([genesis.clone()]).unwrap().view, 0);
        assert_eq!(pick_report_certificate([]), None);
        // A TC whose HighQC is not below it is never offered.
        let bad = H2TimeoutCertificate {
            high_qc: quorum_certificate_to_h2(&vote_qc(40)).unwrap(),
            ..timeout_certificate_to_h2(&tc(40, vote_qc(39))).unwrap()
        };
        assert_eq!(ReportCandidate::tc(&bad, B256::ZERO), None);
    }

    #[test]
    fn v_m_is_the_lower_of_view_and_cert_plus_one() {
        assert_eq!(report_v_m(50, 40), 41);
        assert_eq!(report_v_m(41, 40), 41);
        // A node that adopted a late QC above the view it is in.
        assert_eq!(report_v_m(30, 40), 30);
        assert_eq!(report_v_m(0, 0), 0);
        assert_eq!(report_v_m(5, 0), 1);
        assert_eq!(report_v_m(u64::MAX, u64::MAX), u64::MAX);
        let nonce = fresh_nonce();
        let body = report(1, 30, qc_candidate(&vote_qc(40), false), nonce);
        let decoded = ViewReport::decode(&body).unwrap();
        assert_eq!(decoded.v_m, 30);
        assert!(check_report(identity(), &set(), None, nonce, &body).is_ok());
    }

    #[test]
    fn serve_limiter_answers_a_peer_once_a_second() {
        let mut limiter = ServeLimiter::default();
        let (a, b) = (PeerId::random(), PeerId::random());
        let t0 = Instant::now();
        assert!(limiter.admit(a, t0));
        assert!(!limiter.admit(a, t0 + Duration::from_millis(999)));
        assert!(limiter.admit(b, t0 + Duration::from_millis(10)));
        assert!(limiter.admit(a, t0 + Duration::from_secs(1)));
        assert!(!limiter.admit(a, t0 + Duration::from_millis(1500)));
    }

    // ------------------------------------------------------------ checks

    #[test]
    fn refusals_and_their_penalties() {
        let set = set();
        let nonce = fresh_nonce();
        let good = report(1, 41, qc_candidate(&vote_qc(40), false), nonce);
        let check = |body: &[u8]| check_report(identity(), &set, Some(0), nonce, body);
        assert!(check(&good).is_ok());

        // Check 1.
        let mut long = good.clone();
        long.push(0);
        assert_eq!(check(&long).unwrap_err(), ReportRefusal::Trailing);
        assert_eq!(
            check(&good[..good.len() - 1]).unwrap_err(),
            ReportRefusal::Truncated
        );
        let mut version = good.clone();
        version[0] = 2;
        assert_eq!(check(&version).unwrap_err(), ReportRefusal::Version);
        assert_eq!(
            check(&vec![1; REPORT_CAP + 1]).unwrap_err(),
            ReportRefusal::Cap
        );
        let mut kind = good.clone();
        kind[13] = 4;
        assert_eq!(check(&kind).unwrap_err(), ReportRefusal::Kind);
        // Check 2: not a member, and this node itself.
        let outsider = build_report(4, 41, qc_candidate(&vote_qc(40), false), nonce, signer(4));
        assert_eq!(
            check(&outsider.unwrap()).unwrap_err(),
            ReportRefusal::Member
        );
        let own = report(0, 41, qc_candidate(&vote_qc(40), false), nonce);
        assert_eq!(check(&own).unwrap_err(), ReportRefusal::OwnIndex);
        // Check 3: signed by another member.
        let forged = build_report(1, 41, qc_candidate(&vote_qc(40), false), nonce, signer(2));
        assert_eq!(
            check(&forged.unwrap()).unwrap_err(),
            ReportRefusal::Signature
        );
        // Check 4: a Vote QC sent as Commit, a forged aggregate.
        let relabelled = report(
            1,
            41,
            ReportCandidate {
                kind: ReportCertKind::CommitQc,
                ..qc_candidate(&vote_qc(40), false)
            },
            nonce,
        );
        assert_eq!(check(&relabelled).unwrap_err(), ReportRefusal::QcAggregate);
        let mut bad_qc = vote_qc(40);
        bad_qc.aggregate_signature = vote_qc(39).aggregate_signature;
        let bad = report(1, 41, qc_candidate(&bad_qc, false), nonce);
        assert_eq!(check(&bad).unwrap_err(), ReportRefusal::QcAggregate);
        // Check 5: v_m above cert.view + 1 (built by hand: the responder never
        // signs it).
        let mut low = ViewReport::decode(&good).unwrap();
        low.v_m = 42;
        low.signature = signer(1)(42, nonce, low.cert_digest()).unwrap().to_bytes();
        assert_eq!(check(&low.encode()).unwrap_err(), ReportRefusal::Bound);

        for (refusal, penalized) in [
            (ReportRefusal::Cap, true),
            (ReportRefusal::Truncated, true),
            (ReportRefusal::Version, true),
            (ReportRefusal::Trailing, true),
            (ReportRefusal::Kind, true),
            (ReportRefusal::Member, false),
            (ReportRefusal::OwnIndex, false),
            (ReportRefusal::Signature, true),
            (ReportRefusal::Changes, true),
            (ReportRefusal::CertDecode, true),
            (ReportRefusal::QcAggregate, true),
            (ReportRefusal::TcHighQc, true),
            (ReportRefusal::TcAggregate, true),
            (ReportRefusal::Bound, false),
        ] {
            assert_eq!(refusal.penalized(), penalized, "{refusal}");
        }
    }

    // ------------------------------------------------------------ rounds

    #[test]
    fn rounds_need_2f_plus_1_distinct_other_members_of_one_round() {
        // n = 4, f = 1: 3 others are needed, which is everyone but this node.
        let mut rounds = ViewReportRounds::new(0, 4, 1);
        assert_eq!(rounds.needed(), 3);
        let t0 = Instant::now();
        assert_eq!(rounds.next_round_at(t0), Some(t0));
        let first = fresh_nonce();
        assert_eq!(rounds.start_round(first, t0).unwrap(), vec![1, 2, 3]);
        assert_eq!(
            rounds.next_round_at(t0),
            Some(t0 + VIEW_REPORT_ROUND_INTERVAL)
        );
        assert_eq!(
            rounds.record(first, 1, 10),
            RecordOutcome::Counted { count: 1 }
        );
        // The same member again does not count twice.
        assert_eq!(
            rounds.record(first, 1, 12),
            RecordOutcome::Counted { count: 1 }
        );
        // Self and non-members never count.
        assert_eq!(rounds.record(first, 0, 99), RecordOutcome::NotCounted);
        assert_eq!(rounds.record(first, 4, 99), RecordOutcome::NotCounted);
        assert_eq!(
            rounds.record(first, 2, 11),
            RecordOutcome::Counted { count: 2 }
        );

        // A new round discards the first: its replies are stale now, and
        // counts never combine across rounds.
        let second = fresh_nonce();
        rounds.start_round(second, t0 + VIEW_REPORT_ROUND_INTERVAL);
        assert_eq!(rounds.record(first, 3, 50), RecordOutcome::Stale);
        assert_eq!(
            rounds.record(second, 3, 20),
            RecordOutcome::Counted { count: 1 }
        );
        assert_eq!(
            rounds.record(second, 1, 21),
            RecordOutcome::Counted { count: 2 }
        );
        let floor = ViewReportFloor {
            w0: 21,
            floor: 23,
            members: 3,
        };
        assert_eq!(rounds.record(second, 2, 7), RecordOutcome::Completed(floor));
        assert_eq!(rounds.outcome(), Some(floor));
        assert_eq!(
            floor_log_line(&floor),
            "journal missing, vote floor 23 (W0 from 3 members)"
        );
        // Final: nothing changes it, and no round starts.
        assert_eq!(
            rounds.record(second, 3, 1000),
            RecordOutcome::AlreadyComplete
        );
        assert_eq!(rounds.start_round(fresh_nonce(), t0), None);
        assert_eq!(rounds.next_round_at(t0), None);
        assert_eq!(rounds.rounds_started(), 2);
    }

    #[test]
    fn genesis_only_round_gives_floor_2() {
        // n = 7, f = 2: 5 others.
        let mut rounds = ViewReportRounds::new(6, 7, 2);
        let nonce = fresh_nonce();
        assert_eq!(rounds.start_round(nonce, Instant::now()).unwrap().len(), 6);
        for member in 0..4 {
            assert!(matches!(
                rounds.record(nonce, member, 0),
                RecordOutcome::Counted { .. }
            ));
        }
        assert_eq!(
            rounds.record(nonce, 4, 0),
            RecordOutcome::Completed(ViewReportFloor {
                w0: 0,
                floor: 2,
                members: 5
            })
        );
        rounds.reset();
        assert_eq!(rounds.outcome(), None);
        assert_eq!(rounds.record(nonce, 5, 0), RecordOutcome::Stale);
    }

    #[test]
    fn no_round_means_stale() {
        let mut rounds = ViewReportRounds::new(0, 4, 1);
        assert_eq!(rounds.record(fresh_nonce(), 1, 3), RecordOutcome::Stale);
        assert_eq!(rounds.current_nonce(), None);
    }

    // ------------------------------------------------------------ codec

    #[test]
    fn framing_round_trip() {
        let nonce = fresh_nonce();
        let wire = encode_request(&ViewReportRequest(nonce)).unwrap();
        assert_eq!(wire[0], 32);
        let decoded = block_on(read_request(&mut futures::io::Cursor::new(wire))).unwrap();
        assert_eq!(decoded.0, nonce);

        let body = report(1, 41, qc_candidate(&vote_qc(40), false), nonce);
        let wire = encode_response(&ViewReportResponse(body.clone())).unwrap();
        assert_eq!(wire[0], 0);
        let decoded = block_on(read_response(&mut futures::io::Cursor::new(wire))).unwrap();
        assert_eq!(decoded.0, body);

        // A cap-sized body round-trips too.
        let max = vec![7u8; REPORT_CAP];
        let wire = encode_response(&ViewReportResponse(max.clone())).unwrap();
        let decoded = block_on(read_response(&mut futures::io::Cursor::new(wire))).unwrap();
        assert_eq!(decoded.0, max);
    }

    /// A varint followed by nothing: a refusal here happened before any
    /// decompression (there is nothing to decompress).
    fn varint_only(response: bool, len: usize) -> Vec<u8> {
        let mut wire = Vec::new();
        if response {
            wire.push(0);
        }
        encode_uvarint(len, &mut wire);
        wire
    }

    #[test]
    fn caps_are_checked_on_the_varint() {
        let refused = |wire: Vec<u8>, response: bool| {
            let mut io = futures::io::Cursor::new(wire);
            let error = if response {
                block_on(read_response(&mut io)).unwrap_err()
            } else {
                block_on(read_request(&mut io)).unwrap_err()
            };
            // Refused by the varint, not by running out of input.
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        };
        refused(varint_only(true, REPORT_CAP + 1), true);
        refused(varint_only(false, 33), false);
        refused(varint_only(false, 31), false);
        refused(varint_only(false, 0), false);
        // Writers refuse too.
        assert!(encode_response(&ViewReportResponse(vec![0; REPORT_CAP + 1])).is_err());

        // A non-zero response code.
        let mut wire = encode_response(&ViewReportResponse(vec![1; 10])).unwrap();
        wire[0] = 1;
        assert!(block_on(read_response(&mut futures::io::Cursor::new(wire))).is_err());
    }

    #[test]
    fn decompressed_length_must_equal_the_varint() {
        // Frames of 40 bytes under a varint of 32 (a request), and of 20
        // bytes under a varint of 32.
        for (declared, actual) in [(32usize, 40usize), (32, 20)] {
            let framed = crate::snappy_pool::frame_encode(&vec![9u8; actual]).unwrap();
            let mut wire = Vec::new();
            encode_uvarint(declared, &mut wire);
            wire.extend_from_slice(&framed);
            assert!(
                block_on(read_request(&mut futures::io::Cursor::new(wire))).is_err(),
                "{declared} vs {actual}"
            );
        }
        // The same for a response.
        let framed = crate::snappy_pool::frame_encode(&[3u8; 300]).unwrap();
        let mut wire = vec![0];
        encode_uvarint(200, &mut wire);
        wire.extend_from_slice(&framed);
        assert!(block_on(read_response(&mut futures::io::Cursor::new(wire))).is_err());
    }

    #[test]
    fn keys_derive() {
        // The test set's keys are distinct (guards the helpers above).
        let keys: Vec<BlsPublicKey> = (0..4).map(|i| secret(i).public_key()).collect();
        for i in 0..4 {
            for j in i + 1..4 {
                assert_ne!(keys[i].to_bytes(), keys[j].to_bytes());
            }
        }
    }
}
