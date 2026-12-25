//! V14-1: the signed view report (`/rpc/view_report/1/ssz_snappy`).
//!
//! A validator that starts without its consensus journal (AM43) asks every
//! member for its certificate with the maximal `enter()`, signed over a fresh
//! nonce. Once 2f+1 distinct other members of one round answered with a
//! report that passes checks 1-5, its vote floor is `VAT(N0)`, N0 being the
//! highest `enter(cert)` among them (`W0 + 2` at tenure 1).
//!
//! This module holds the wire (codec, body layout, caps, the `jc_ssz` join
//! certificate), the requester's checks, the responder's choice of
//! certificate, the per-peer serve limit, and the requester's round logic as
//! a pure state machine. The node layer (consensus orchestrator) drives it:
//! it owns the engine, the key and the validator set.
//!
//! The body is not SSZ despite the protocol suffix: it is the fixed
//! little-endian layout of the v1.4 spec (n42-rs `docs/V14_SPEC_DRAFT.md`,
//! V14-1, rs main 50dec4f0f), byte for byte the layout of gov5
//! (`internal/consensus/hotstuff/view_report.go`) and n42-rs
//! (`crates/n42/h2-wire/src/view_report.rs`).

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::time::{Duration, Instant};

use alloy_primitives::{B256, keccak256};
use futures::prelude::*;
use libp2p::{PeerId, StreamProtocol, request_response};
use n42_consensus::protocol::quorum::{
    ConsensusSigningProfile, commit_changes_hash_admissible, verify_commit_qc_with_profile,
    verify_qc_with_profile, verify_tc_with_profile,
};
use n42_consensus::{JoinCertificate, LeaderSchedule, ValidatorSet};
use n42_primitives::BlsSignature;
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    H2V4ChainIdentity, QuorumCertificate, TimeoutCertificate, h2_v4_timeout_signing_message,
    h2_v4_view_report_signing_message,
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
/// The codec's validator-set bound.
pub const REPORT_MAX_VALIDATORS: usize = 4096;
/// The largest QC at 4,096 validators (`qc_ssz`).
pub const REPORT_MAX_QC: usize = 8 + (4 + 32) + (4 + 96) + (4 + 2 + REPORT_MAX_VALIDATORS / 8);
/// The largest TC at 4,096 validators (`tc_ssz`, its HighQC included).
pub const REPORT_MAX_TC: usize =
    8 + (4 + 96) + (4 + 2 + REPORT_MAX_VALIDATORS / 8) + (4 + REPORT_MAX_QC);
/// The largest JC at 4,096 validators: f + 1 = 1,366 entries, each in a group
/// of its own (`2 + 10·g + 2·(f+1) + 96`).
pub const REPORT_MAX_JC: usize = {
    let entries = (REPORT_MAX_VALIDATORS - 1) / 3 + 1;
    2 + 10 * entries + 2 * entries + 96
};
/// The response body cap: `REPORT_FIXED` + the largest certificate, the JC.
/// It was 1,438 (a TC) before the JC amendment.
pub const REPORT_CAP: usize = REPORT_FIXED + REPORT_MAX_JC;
const _: () = assert!(
    REPORT_MAX_QC == 662
        && REPORT_MAX_TC == 1292
        && REPORT_MAX_JC == 16_490
        && REPORT_CAP == 16_636
);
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
    /// A join certificate (`jc_ssz`); changes_hash zero.
    Jc = 4,
}

impl ReportCertKind {
    pub fn from_u8(kind: u8) -> Option<Self> {
        match kind {
            1 => Some(Self::VoteQc),
            2 => Some(Self::CommitQc),
            3 => Some(Self::Tc),
            4 => Some(Self::Jc),
            _ => None,
        }
    }

    /// The responder's tie order after `enter()` and the view: QC, then TC,
    /// then JC (fewest pairings for the requester first).
    fn rank(self) -> u8 {
        match self {
            Self::VoteQc | Self::CommitQc => 3,
            Self::Tc => 2,
            Self::Jc => 1,
        }
    }
}

// ---------------------------------------------------------------- enter()

/// The chain's view-entry rule (tenure amendment): the view a certificate
/// lets its holder enter. A QC of view c enters c + 1 (the genesis QC 1), a
/// TC of view t enters `VAT(t)` under the leader schedule, a JC enters
/// `min(view_i) = JC.view + 1`. It is the engine's own `view_after_tc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnterRule {
    pub schedule: LeaderSchedule,
    /// Views per epoch (0: one epoch), for VAT's epoch clamp.
    pub epoch_length: u64,
}

impl EnterRule {
    /// Tenure 1 without rotation: every certificate enters `view + 1`.
    pub const TENURE_1: Self = Self {
        schedule: LeaderSchedule {
            tenure: 1,
            rotate_on_timeout_from: None,
        },
        epoch_length: 0,
    };

    /// `ViewAfterTimeout(t)` (sync standard 10.4).
    pub fn vat(&self, tc_view: u64) -> u64 {
        self.schedule.view_after_tc(tc_view, self.epoch_length)
    }

    /// `enter(cert)` of a certificate of `kind` and `view` (a JC's view is
    /// `min(view_i) - 1`). Saturates at the last view.
    pub fn enter(&self, kind: ReportCertKind, view: u64) -> u64 {
        match kind {
            ReportCertKind::Tc => self.vat(view),
            ReportCertKind::VoteQc | ReportCertKind::CommitQc | ReportCertKind::Jc => {
                view.saturating_add(1)
            }
        }
    }

    /// The V14-1 floor of a completed round: `VAT(N0)`; N0 is at least 1
    /// (the genesis QC enters 1), so a genesis-only round gives `VAT(1)`.
    pub fn floor(&self, n0: u64) -> u64 {
        self.vat(n0.max(1))
    }
}

// ---------------------------------------------------------------- jc_ssz

/// Why a `jc_ssz` does not decode canonically against the set. Each is one
/// of the spec's `jc_*` check ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JcRefusal {
    /// `jc_length`: the JC ends inside its layout, or bytes follow the
    /// aggregate.
    Length,
    /// `jc_no_group`: g = 0.
    NoGroup,
    /// `jc_empty_group`: a group with count 0.
    EmptyGroup,
    /// `jc_view_order`: group views not strictly ascending.
    ViewOrder,
    /// `jc_signer_order`: signers not strictly ascending within a group.
    SignerOrder,
    /// `jc_duplicate`: a signer in two groups.
    Duplicate,
    /// `jc_count`: not exactly f + 1 entries.
    Count,
    /// `jc_non_member`: a signer index >= n.
    NonMember,
    /// `jc_view_zero`: a group at view 0.
    ViewZero,
}

/// A join certificate in its wire form (`jc_ssz`): groups `(view, signers)`
/// with views strictly ascending and signers strictly ascending within a
/// group, f + 1 entries in all, then one aggregate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireJoinCertificate {
    pub groups: Vec<(u64, Vec<u16>)>,
    pub aggregate: [u8; 96],
}

impl WireJoinCertificate {
    /// `min(view_i)`: the view the JC enters.
    pub fn enter(&self) -> u64 {
        self.groups.first().map_or(0, |(view, _)| *view)
    }

    /// `JC.view = min(view_i) - 1`.
    pub fn view(&self) -> u64 {
        self.enter().saturating_sub(1)
    }

    /// The canonical bytes: `g u16 ‖ (view u64 ‖ count u16 ‖ signer u16*)*
    /// ‖ aggregate (96)`, little-endian.
    pub fn encode(&self) -> Vec<u8> {
        let entries: usize = self.groups.iter().map(|(_, s)| s.len()).sum();
        let mut out = Vec::with_capacity(2 + 10 * self.groups.len() + 2 * entries + 96);
        out.extend_from_slice(&(self.groups.len() as u16).to_le_bytes());
        for (view, signers) in &self.groups {
            out.extend_from_slice(&view.to_le_bytes());
            out.extend_from_slice(&(signers.len() as u16).to_le_bytes());
            for signer in signers {
                out.extend_from_slice(&signer.to_le_bytes());
            }
        }
        out.extend_from_slice(&self.aggregate);
        out
    }

    /// Decodes `jc_ssz` canonically against a set of `n` members (strict:
    /// every rule of the amendment, no trailing bytes). The layout follows
    /// from the entries alone, so a decoded JC re-encodes to `bytes`.
    pub fn decode(bytes: &[u8], n: usize) -> Result<Self, JcRefusal> {
        let mut at = 0usize;
        let mut take = |len: usize| -> Result<&[u8], JcRefusal> {
            let end = at.checked_add(len).ok_or(JcRefusal::Length)?;
            let out = bytes.get(at..end).ok_or(JcRefusal::Length)?;
            at = end;
            Ok(out)
        };
        let u16_at = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
        let g = u16_at(take(2)?);
        if g == 0 {
            return Err(JcRefusal::NoGroup);
        }
        let mut groups: Vec<(u64, Vec<u16>)> = Vec::with_capacity(usize::from(g));
        let mut seen = std::collections::BTreeSet::new();
        let mut entries = 0usize;
        for _ in 0..g {
            let view = u64::from_le_bytes(take(8)?.try_into().expect("8 bytes"));
            if view == 0 {
                return Err(JcRefusal::ViewZero);
            }
            if groups.last().is_some_and(|(last, _)| *last >= view) {
                return Err(JcRefusal::ViewOrder);
            }
            let count = u16_at(take(2)?);
            if count == 0 {
                return Err(JcRefusal::EmptyGroup);
            }
            let mut signers = Vec::with_capacity(usize::from(count));
            for _ in 0..count {
                let signer = u16_at(take(2)?);
                if usize::from(signer) >= n {
                    return Err(JcRefusal::NonMember);
                }
                if signers.last().is_some_and(|last| *last >= signer) {
                    return Err(JcRefusal::SignerOrder);
                }
                if !seen.insert(signer) {
                    return Err(JcRefusal::Duplicate);
                }
                signers.push(signer);
            }
            entries += signers.len();
            groups.push((view, signers));
        }
        let aggregate: [u8; 96] = take(96)?.try_into().expect("96 bytes");
        if at != bytes.len() {
            return Err(JcRefusal::Length);
        }
        let f = n.saturating_sub(1) / 3;
        if entries != f + 1 {
            return Err(JcRefusal::Count);
        }
        Ok(Self { groups, aggregate })
    }

    /// The engine's JC in its wire form. `None` when it has no entry, or a
    /// signer or a repeated `(signer, view)` the wire cannot carry.
    pub fn from_engine(jc: &JoinCertificate) -> Option<Self> {
        let mut entries: Vec<(u64, u16)> = jc
            .entries
            .iter()
            .map(|(signer, view)| Some((*view, u16::try_from(*signer).ok()?)))
            .collect::<Option<_>>()?;
        entries.sort_unstable();
        let mut groups: Vec<(u64, Vec<u16>)> = Vec::new();
        for (view, signer) in entries {
            match groups.last_mut() {
                Some((last, signers)) if *last == view => {
                    if signers.last() == Some(&signer) {
                        return None;
                    }
                    signers.push(signer);
                }
                _ => groups.push((view, vec![signer])),
            }
        }
        if groups.is_empty() {
            return None;
        }
        Some(Self {
            groups,
            aggregate: jc.aggregate_signature.to_bytes(),
        })
    }

    /// `jc_aggregate`: AggregateVerify over `(pk_signer_i, base(4, view_i))`,
    /// the keys of one view summed (one pairing per distinct view, plus one).
    pub fn verify(&self, identity: H2V4ChainIdentity, set: &ValidatorSet) -> bool {
        let Ok(aggregate) = BlsSignature::from_bytes(&self.aggregate) else {
            return false;
        };
        let messages: Vec<[u8; 56]> = self
            .groups
            .iter()
            .map(|(view, _)| h2_v4_timeout_signing_message(identity, *view))
            .collect();
        let mut groups = Vec::with_capacity(self.groups.len());
        for ((_, signers), message) in self.groups.iter().zip(&messages) {
            let mut keys = Vec::with_capacity(signers.len());
            for signer in signers {
                let Ok(key) = set.get_public_key(u32::from(*signer)) else {
                    return false;
                };
                keys.push(key);
            }
            groups.push((message.as_slice(), keys));
        }
        AggregateSignature::verify_h2_v4_multi_message(&groups, &aggregate).is_ok()
    }
}

// ---------------------------------------------------------------- body

/// A decoded response body (check 1 only: nothing is verified yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewReport {
    pub member: u32,
    pub v_m: u64,
    /// Raw `cert_kind`; checked against [`ReportCertKind`] at check 4.
    pub kind: u8,
    pub changes_hash: B256,
    pub cert: Vec<u8>,
    pub signature: [u8; 96],
}

impl ViewReport {
    /// Check 1: caps and layout, version 1, no trailing bytes. The kind is
    /// read at check 4, after the signature that covers it.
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
        let total = REPORT_FIXED
            .checked_add(cert_len)
            .ok_or(ReportRefusal::Truncated)?;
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

/// Why a reply does not count. [`Self::check`] is the spec's check number
/// and [`Self::check_id`] its check id (vectors schema 5); checks 1, 3 and
/// 4 are provable faults of the responder.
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
    /// Check 2: m is not a member of the set.
    Member,
    /// Check 2: m is this node.
    OwnIndex,
    /// Check 3: the signature does not verify over this round's nonce.
    Signature,
    /// Check 4: cert_kind other than 1-4.
    Kind,
    /// Check 4: kind 1 or 4 with a non-zero changes_hash.
    Changes,
    /// Check 4: the QC or TC does not decode canonically.
    CertDecode,
    /// Check 4: the QC, or the TC's HighQC, is of a view that is void on this chain.
    VoidView(u64),
    /// Check 4, kinds 1-2: the QC aggregate does not verify in its domain
    /// (or a Commit QC of view 0).
    QcAggregate,
    /// Check 4, kind 3: `high_qc.view >= tc.view`, or the HighQC is not an
    /// admissible embedded QC.
    TcHighQc,
    /// Check 4, kind 3: the TC aggregate does not verify.
    TcAggregate,
    /// Check 4, kind 4: the JC does not decode canonically against the set.
    Jc(JcRefusal),
    /// Check 4, kind 4: the JC aggregate does not verify.
    JcAggregate,
    /// Check 5: `enter(cert) < v_m`.
    Bound,
}

impl ReportRefusal {
    /// The spec's check number (1-5).
    pub fn check(self) -> u8 {
        match self {
            Self::Cap | Self::Truncated | Self::Version | Self::Trailing => 1,
            Self::Member | Self::OwnIndex => 2,
            Self::Signature => 3,
            Self::Kind
            | Self::Changes
            | Self::CertDecode
            | Self::VoidView(_)
            | Self::QcAggregate
            | Self::TcHighQc
            | Self::TcAggregate
            | Self::Jc(_)
            | Self::JcAggregate => 4,
            Self::Bound => 5,
        }
    }

    /// The spec's check id ("Test vectors", check-id table).
    pub fn check_id(self) -> &'static str {
        match self {
            Self::Cap => "over_cap",
            Self::Truncated | Self::Trailing => "body_length",
            Self::Version => "version",
            Self::Member | Self::OwnIndex => "non_member",
            Self::Signature => "signature",
            Self::Kind => "unknown_kind",
            Self::Changes => "changes_hash",
            Self::CertDecode => "cert_encoding",
            Self::VoidView(_) => "void_view",
            Self::QcAggregate => "qc_aggregate",
            Self::TcHighQc => "tc_high_qc",
            Self::TcAggregate => "tc_aggregate",
            Self::Jc(JcRefusal::Length) => "jc_length",
            Self::Jc(JcRefusal::NoGroup) => "jc_no_group",
            Self::Jc(JcRefusal::EmptyGroup) => "jc_empty_group",
            Self::Jc(JcRefusal::ViewOrder) => "jc_view_order",
            Self::Jc(JcRefusal::SignerOrder) => "jc_signer_order",
            Self::Jc(JcRefusal::Duplicate) => "jc_duplicate",
            Self::Jc(JcRefusal::Count) => "jc_count",
            Self::Jc(JcRefusal::NonMember) => "jc_non_member",
            Self::Jc(JcRefusal::ViewZero) => "jc_view_zero",
            Self::JcAggregate => "jc_aggregate",
            Self::Bound => "bound",
        }
    }

    /// A failure of check 1, 3 or 4 counts against the peer with the weight
    /// of one gossip Reject; checks 2 and 5 are stale or misaddressed. A void view says
    /// nothing about who names it.
    pub fn penalized(self) -> bool {
        !matches!(self, Self::VoidView(_)) && matches!(self.check(), 1 | 3 | 4)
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
            Self::VoidView(_) => "void view",
            Self::QcAggregate => "QC aggregate",
            Self::TcHighQc => "TC HighQC",
            Self::TcAggregate => "TC aggregate",
            Self::Jc(_) => self.check_id(),
            Self::JcAggregate => "JC aggregate",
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
    /// A JC: used for W0 and N0 only (v1.4 enters no view on a received JC).
    Jc(WireJoinCertificate),
}

/// A reply that passed checks 1-5.
#[derive(Clone, Debug)]
pub struct CountedReport {
    pub member: u32,
    pub v_m: u64,
    pub kind: ReportCertKind,
    /// The certificate's view (a JC's is `min(view_i) - 1`): the W0
    /// candidate.
    pub cert_view: u64,
    /// `enter(cert)`: the N0 candidate.
    pub enter: u64,
    pub certificate: ReportCertificate,
}

pub(crate) fn is_genesis_qc(qc: &H2QuorumCertificate) -> bool {
    qc.view == 0
        && qc.block_hash == B256::ZERO
        && qc.aggregate_signature.is_empty()
        && qc.signers_bitmap.is_empty()
}

fn refuse_void_view(view: u64) -> Result<(), ReportRefusal> {
    if n42_consensus::void_views::is_void(view) {
        return Err(ReportRefusal::VoidView(view));
    }
    Ok(())
}

/// Decodes a QC and requires the canonical encoding, and a view that is not void.
pub(crate) fn canonical_qc(bytes: &[u8]) -> Result<H2QuorumCertificate, ReportRefusal> {
    let qc = decode_h2_qc(bytes).map_err(|_| ReportRefusal::CertDecode)?;
    if encode_h2_qc(&qc).map_err(|_| ReportRefusal::CertDecode)? != bytes {
        return Err(ReportRefusal::CertDecode);
    }
    refuse_void_view(qc.view)?;
    Ok(qc)
}

pub(crate) fn canonical_tc(bytes: &[u8]) -> Result<H2TimeoutCertificate, ReportRefusal> {
    let tc = decode_h2_tc(bytes).map_err(|_| ReportRefusal::CertDecode)?;
    if encode_h2_tc(&tc).map_err(|_| ReportRefusal::CertDecode)? != bytes {
        return Err(ReportRefusal::CertDecode);
    }
    refuse_void_view(tc.high_qc.view)?;
    Ok(tc)
}

pub(crate) fn native_qc(qc: H2QuorumCertificate) -> Result<QuorumCertificate, ReportRefusal> {
    quorum_certificate_from_h2(qc).map_err(|_| ReportRefusal::CertDecode)
}

/// A HighQC embedded in a TC: genesis, Vote or Commit domain, through the
/// gossip path's verifiers. The caller has already refused a non-zero
/// changes_hash on H2-v4 (ruling A), so the Commit domain is over zero.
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
    native.view > 0 && verify_commit_qc_with_profile(native, set, &changes, profile).is_ok()
}

/// The requester's checks 1-5 of a reply to the round of `nonce`, in that
/// order (the first that fails is the refusal).
///
/// `set` is the validator set (Profile 1: the genesis set); `own_index` is
/// this node's member index (`None` when it holds none); `rule` is the
/// genesis's view-entry rule for check 5. Certificates are checked through
/// the engine's verification (`n42_consensus::protocol::quorum`), which also
/// applies V14-3's cache of failed aggregate checks.
pub fn check_report(
    identity: H2V4ChainIdentity,
    set: &ValidatorSet,
    own_index: Option<u32>,
    nonce: B256,
    body: &[u8],
    rule: EnterRule,
) -> Result<CountedReport, ReportRefusal> {
    // Check 1: caps, layout, version, no trailing bytes.
    let report = ViewReport::decode(body)?;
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
    // Check 4: a known kind, the certificate canonical and verified.
    let kind = ReportCertKind::from_u8(report.kind).ok_or(ReportRefusal::Kind)?;
    let profile = ConsensusSigningProfile::H2V4(identity);
    // Ruling A: on H2-v4 the Commit domain is signed over zero; kinds 2 and
    // 3 carrying a non-zero changes_hash are refused before any decode or
    // pairing (kinds 1 and 4 refuse it below, as before).
    if matches!(kind, ReportCertKind::CommitQc | ReportCertKind::Tc)
        && !commit_changes_hash_admissible(profile, &report.changes_hash)
    {
        return Err(ReportRefusal::Changes);
    }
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
                || verify_commit_qc_with_profile(&qc, set, &report.changes_hash, profile).is_err()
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
            // Also refuses every TC of view 0: no HighQC is below it, so
            // enter() is never evaluated at t = 0.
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
        ReportCertKind::Jc => {
            if report.changes_hash != B256::ZERO {
                return Err(ReportRefusal::Changes);
            }
            let jc = WireJoinCertificate::decode(&report.cert, set.len() as usize)
                .map_err(ReportRefusal::Jc)?;
            if !jc.verify(identity, set) {
                return Err(ReportRefusal::JcAggregate);
            }
            (jc.view(), ReportCertificate::Jc(jc))
        }
    };
    // Check 5: enter(cert) >= v_m under the genesis's rule.
    let enter = rule.enter(kind, cert_view);
    if enter < report.v_m {
        return Err(ReportRefusal::Bound);
    }
    Ok(CountedReport {
        member: report.member,
        v_m: report.v_m,
        kind,
        cert_view,
        enter,
        certificate,
    })
}

// ---------------------------------------------------------------- responder

/// A certificate the responder holds and has verified, in wire form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportCandidate {
    pub kind: ReportCertKind,
    pub view: u64,
    /// `enter(cert)` under the chain's rule.
    pub enter: u64,
    pub changes_hash: B256,
    pub cert: Vec<u8>,
}

impl ReportCandidate {
    /// A QC in its domain (`changes_hash` zero for the Vote domain); it
    /// enters `view + 1`.
    pub fn qc(qc: &H2QuorumCertificate, commit_domain: bool, changes_hash: B256) -> Option<Self> {
        Some(Self {
            kind: if commit_domain {
                ReportCertKind::CommitQc
            } else {
                ReportCertKind::VoteQc
            },
            view: qc.view,
            enter: qc.view.saturating_add(1),
            changes_hash: if commit_domain {
                changes_hash
            } else {
                B256::ZERO
            },
            cert: encode_h2_qc(qc).ok()?,
        })
    }

    /// A TC, entering `VAT(view)`; `changes_hash` is the one of a
    /// Commit-domain HighQC (zero for a Vote-domain or genesis HighQC, and on
    /// Profile 1). A TC whose HighQC is not below it (every TC of view 0) is
    /// not offered: the requester refuses it.
    pub fn tc(tc: &H2TimeoutCertificate, changes_hash: B256, rule: EnterRule) -> Option<Self> {
        if tc.high_qc.view >= tc.view {
            return None;
        }
        Some(Self {
            kind: ReportCertKind::Tc,
            view: tc.view,
            enter: rule.vat(tc.view),
            changes_hash,
            cert: encode_h2_tc(tc).ok()?,
        })
    }

    /// A JC, entering `min(view_i)`; changes_hash zero.
    pub fn jc(jc: &WireJoinCertificate) -> Self {
        Self {
            kind: ReportCertKind::Jc,
            view: jc.view(),
            enter: jc.enter(),
            changes_hash: B256::ZERO,
            cert: jc.encode(),
        }
    }
}

/// The certificate with the maximal `enter()`; on a tie the higher view,
/// then QC, TC, JC (fewest pairings first). Certificates that would not fit
/// the body are skipped.
pub fn pick_report_certificate(
    candidates: impl IntoIterator<Item = ReportCandidate>,
) -> Option<ReportCandidate> {
    candidates
        .into_iter()
        .filter(|candidate| REPORT_FIXED + candidate.cert.len() <= REPORT_CAP)
        .max_by_key(|candidate| (candidate.enter, candidate.view, candidate.kind.rank()))
}

/// `v_m = min(current view, enter(cert))`.
pub fn report_v_m(current_view: u64, enter: u64) -> u64 {
    current_view.min(enter)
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
    let v_m = report_v_m(current_view, certificate.enter);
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

/// The responder's per-peer limit (n42-90 ruling 2026-12-03): **any** peer
/// is answered, at most once per interval; an excess request gets no reply.
/// There is no global limit.
///
/// - Known members (configured bindings, `ValidatorInfo.p2p_peer_id`, or
///   peers authenticated as a validator) are tracked in their own map: they
///   are always answered once per interval and are never evicted to make
///   room for strangers. That map holds at most one entry per member peer.
/// - Strangers are tracked in a bounded map. Entries past their interval are
///   pruned first; when it is still full the entry with the oldest answer is
///   evicted, so a new stranger is answered rather than refused.
#[derive(Debug)]
pub struct ServeLimiter {
    interval: Duration,
    capacity: usize,
    members: HashMap<PeerId, Instant>,
    strangers: HashMap<PeerId, (Instant, u64)>,
    /// `(answered at, insertion seq)` -> stranger, oldest first.
    stranger_order: BTreeMap<(Instant, u64), PeerId>,
    seq: u64,
}

impl Default for ServeLimiter {
    fn default() -> Self {
        Self::new(VIEW_REPORT_SERVE_INTERVAL)
    }
}

impl ServeLimiter {
    /// Strangers remembered at most (the codec's validator bound).
    pub const MAX_STRANGERS: usize = 4096;

    pub fn new(interval: Duration) -> Self {
        Self::with_capacity(interval, Self::MAX_STRANGERS)
    }

    pub fn with_capacity(interval: Duration, capacity: usize) -> Self {
        Self {
            interval,
            capacity: capacity.max(1),
            members: HashMap::new(),
            strangers: HashMap::new(),
            stranger_order: BTreeMap::new(),
            seq: 0,
        }
    }

    /// Whether `peer` may be answered at `now`; records the answer if so.
    /// `known_member` says whether the peer is known to be a member.
    pub fn admit(&mut self, peer: PeerId, known_member: bool, now: Instant) -> bool {
        let interval = self.interval;
        let recent = |last: Instant| now.saturating_duration_since(last) < interval;
        if known_member {
            // A peer that became known keeps no stranger entry.
            if let Some((at, seq)) = self.strangers.remove(&peer) {
                self.stranger_order.remove(&(at, seq));
                if recent(at) {
                    self.members.insert(peer, at);
                    return false;
                }
            }
            if self.members.get(&peer).is_some_and(|last| recent(*last)) {
                return false;
            }
            self.members.insert(peer, now);
            return true;
        }
        if let Some((at, _)) = self.strangers.get(&peer)
            && recent(*at)
        {
            return false;
        }
        if let Some((at, seq)) = self.strangers.remove(&peer) {
            self.stranger_order.remove(&(at, seq));
        }
        // Prune stale entries, oldest first.
        while let Some((&(at, seq), _)) = self.stranger_order.first_key_value() {
            if recent(at) {
                break;
            }
            if let Some(stale) = self.stranger_order.remove(&(at, seq)) {
                self.strangers.remove(&stale);
            }
        }
        // Still full: evict the oldest answer rather than refuse.
        while self.strangers.len() >= self.capacity {
            let Some((_, oldest)) = self.stranger_order.pop_first() else {
                break;
            };
            self.strangers.remove(&oldest);
        }
        self.seq = self.seq.wrapping_add(1);
        self.strangers.insert(peer, (now, self.seq));
        self.stranger_order.insert((now, self.seq), peer);
        true
    }

    /// Strangers tracked (at most the capacity).
    pub fn strangers_tracked(&self) -> usize {
        self.strangers.len()
    }

    /// Members tracked.
    pub fn members_tracked(&self) -> usize {
        self.members.len()
    }
}

/// Why an inbound view report request was not queued (it gets no reply).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeRefusal {
    /// The peer was already answered inside the serve interval.
    RateLimited,
    /// A stranger, and the stranger pending bound is full. The request was
    /// not charged against the limiter.
    StrangerQueueFull,
}

/// One request handed to the node layer and not yet answered.
#[derive(Debug)]
struct PendingServe<C> {
    at: Instant,
    member: bool,
    channel: C,
}

/// The responder's queue of requests waiting for the node layer to sign a
/// reply, with the [`ServeLimiter`] in front of it.
///
/// - The pending bound is a resource guard for **strangers only**: requests
///   from known members never count against it and are never refused for
///   room. Members are bounded by the validator set and the per-peer limit
///   (one queued request per member and interval, each expiring after
///   `pending_for`).
/// - The limiter is charged only when a request is actually queued: a
///   stranger refused because the stranger bound is full is not charged, so
///   it may be answered as soon as room frees up.
///
/// `C` is the reply channel (a libp2p `ResponseChannel` in the service).
#[derive(Debug)]
pub struct ServeQueue<C> {
    limiter: ServeLimiter,
    max_stranger_pending: usize,
    pending_for: Duration,
    pending: HashMap<u64, PendingServe<C>>,
    strangers_pending: usize,
    next_id: u64,
}

impl<C> ServeQueue<C> {
    /// Stranger requests waiting for the node layer at most.
    pub const MAX_STRANGER_PENDING: usize = 1024;
    /// A queued request expires after this (the requester waits 5 s).
    pub const PENDING_FOR: Duration = Duration::from_secs(5);

    pub fn new(limiter: ServeLimiter, max_stranger_pending: usize, pending_for: Duration) -> Self {
        Self {
            limiter,
            max_stranger_pending,
            pending_for,
            pending: HashMap::new(),
            strangers_pending: 0,
            next_id: 0,
        }
    }

    /// Queues a request from `peer`; returns its local id, or the refusal
    /// together with the channel (dropping it closes the stream unanswered).
    pub fn offer(
        &mut self,
        peer: PeerId,
        known_member: bool,
        channel: C,
        now: Instant,
    ) -> Result<u64, (ServeRefusal, C)> {
        self.expire(now);
        // The stranger bound is checked before the limiter is charged, and
        // it never applies to a known member.
        if !known_member && self.strangers_pending >= self.max_stranger_pending {
            return Err((ServeRefusal::StrangerQueueFull, channel));
        }
        // Charges the limiter: from here on the request is queued.
        if !self.limiter.admit(peer, known_member, now) {
            return Err((ServeRefusal::RateLimited, channel));
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        if !known_member {
            self.strangers_pending += 1;
        }
        self.pending.insert(
            id,
            PendingServe {
                at: now,
                member: known_member,
                channel,
            },
        );
        Ok(id)
    }

    /// Removes the request `id` (to answer it, or to drop it unanswered).
    pub fn take(&mut self, id: u64) -> Option<C> {
        let entry = self.pending.remove(&id)?;
        if !entry.member {
            self.strangers_pending -= 1;
        }
        Some(entry.channel)
    }

    /// Requests queued (members and strangers).
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Stranger requests queued (the ones the bound counts).
    pub fn strangers_pending(&self) -> usize {
        self.strangers_pending
    }

    fn expire(&mut self, now: Instant) {
        let pending_for = self.pending_for;
        let mut expired_strangers = 0;
        self.pending.retain(|_, entry| {
            let keep = now.saturating_duration_since(entry.at) < pending_for;
            if !keep && !entry.member {
                expired_strangers += 1;
            }
            keep
        });
        self.strangers_pending -= expired_strangers;
    }
}

impl<C> Default for ServeQueue<C> {
    fn default() -> Self {
        Self::new(
            ServeLimiter::default(),
            Self::MAX_STRANGER_PENDING,
            Self::PENDING_FOR,
        )
    }
}

// ---------------------------------------------------------------- requester

/// The outcome of a completed round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewReportFloor {
    /// The highest `cert.view` among the counted replies.
    pub w0: u64,
    /// The highest `enter(cert)` among the counted replies (W0 + 1 at
    /// tenure 1).
    pub n0: u64,
    /// `VAT(N0)` (`W0 + 2` at tenure 1, also for a genesis-only round:
    /// floor 2).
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
    /// member -> highest counted (cert view, enter) in this round.
    counted: BTreeMap<u32, (u64, u64)>,
}

/// The requester's rounds (no network): one nonce per round, replies counted
/// per distinct other member of that round only, N0 from the first round
/// that reaches 2f+1, after which the result is final.
#[derive(Debug)]
pub struct ViewReportRounds {
    own_index: u32,
    validator_count: u32,
    needed: usize,
    rule: EnterRule,
    round_interval: Duration,
    round: Option<Round>,
    /// No first round before this time.
    not_before: Option<Instant>,
    rounds_started: u64,
    outcome: Option<ViewReportFloor>,
}

impl ViewReportRounds {
    /// `needed` is 2f+1 distinct other members; `rule` gives the floor
    /// `VAT(N0)`.
    pub fn new(
        own_index: u32,
        validator_count: u32,
        fault_tolerance: u32,
        rule: EnterRule,
    ) -> Self {
        Self::with_interval(
            own_index,
            validator_count,
            fault_tolerance,
            rule,
            VIEW_REPORT_ROUND_INTERVAL,
        )
    }

    pub fn with_interval(
        own_index: u32,
        validator_count: u32,
        fault_tolerance: u32,
        rule: EnterRule,
        round_interval: Duration,
    ) -> Self {
        Self {
            own_index,
            validator_count,
            needed: 2 * fault_tolerance as usize + 1,
            rule,
            round_interval,
            round: None,
            not_before: None,
            rounds_started: 0,
            outcome: None,
        }
    }

    /// The first round starts one interval after `now`.
    pub fn after_a_pause(mut self, now: Instant) -> Self {
        self.not_before = Some(now + self.round_interval);
        self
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
                .map_or(self.not_before.unwrap_or(now), |round| {
                    round.started + self.round_interval
                }),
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
    /// the request it answers, with its certificate's view and `enter()`.
    pub fn record(
        &mut self,
        nonce: B256,
        member: u32,
        cert_view: u64,
        enter: u64,
    ) -> RecordOutcome {
        if self.outcome.is_some() {
            return RecordOutcome::AlreadyComplete;
        }
        let Some(round) = self.round.as_mut().filter(|round| round.nonce == nonce) else {
            return RecordOutcome::Stale;
        };
        if member == self.own_index || member >= self.validator_count {
            return RecordOutcome::NotCounted;
        }
        let held = round.counted.entry(member).or_insert((cert_view, enter));
        *held = (held.0.max(cert_view), held.1.max(enter));
        let count = round.counted.len();
        if count < self.needed {
            return RecordOutcome::Counted { count };
        }
        let w0 = round
            .counted
            .values()
            .map(|(view, _)| *view)
            .max()
            .unwrap_or(0);
        let n0 = round
            .counted
            .values()
            .map(|(_, enter)| *enter)
            .max()
            .unwrap_or(0);
        let floor = ViewReportFloor {
            w0,
            n0,
            floor: self.rule.floor(n0),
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
    use n42_primitives::consensus::{h2_v4_commit_signing_message, h2_v4_vote_signing_message};
    use n42_primitives::{BlsPublicKey, BlsSecretKey};

    fn identity() -> H2V4ChainIdentity {
        H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: keccak256(b"view-report-test-genesis"),
        }
    }

    /// Tenure 1: every certificate enters view + 1.
    const T1: EnterRule = EnterRule::TENURE_1;

    /// The replay genesis's rule: tenure 8, epoch 200, rotation from view 0.
    fn t8() -> EnterRule {
        EnterRule {
            schedule: LeaderSchedule {
                tenure: 8,
                rotate_on_timeout_from: Some(0),
            },
            epoch_length: 200,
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

    /// A JC from `(signer, view)` Timeouts, each signed over `base(4, view)`.
    fn engine_jc(entries: &[(u32, u64)]) -> JoinCertificate {
        let signatures: Vec<BlsSignature> = entries
            .iter()
            .map(|(signer, view)| {
                secret(*signer).sign_h2_v4(&h2_v4_timeout_signing_message(identity(), *view))
            })
            .collect();
        let refs: Vec<&BlsSignature> = signatures.iter().collect();
        JoinCertificate {
            entries: entries.to_vec(),
            aggregate_signature: AggregateSignature::aggregate(&refs).unwrap(),
        }
    }

    fn jc(entries: &[(u32, u64)]) -> WireJoinCertificate {
        WireJoinCertificate::from_engine(&engine_jc(entries)).unwrap()
    }

    fn qc_candidate(qc: &QuorumCertificate, commit: bool) -> ReportCandidate {
        ReportCandidate::qc(&quorum_certificate_to_h2(qc).unwrap(), commit, B256::ZERO).unwrap()
    }

    fn tc_candidate(tc: &TimeoutCertificate, rule: EnterRule) -> ReportCandidate {
        ReportCandidate::tc(&timeout_certificate_to_h2(tc).unwrap(), B256::ZERO, rule).unwrap()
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

    /// A body signed by `member` with the given fields as they are (the
    /// responder never builds most of these).
    fn signed_body(member: u32, v_m: u64, kind: u8, changes: B256, cert: Vec<u8>) -> Vec<u8> {
        let mut report = ViewReport {
            member,
            v_m,
            kind,
            changes_hash: changes,
            cert,
            signature: [0; 96],
        };
        report.signature = signer(member)(v_m, NONCE, report.cert_digest())
            .unwrap()
            .to_bytes();
        report.encode()
    }

    const NONCE: B256 = B256::repeat_byte(0x5a);

    /// A report or an answer with a certificate of a void view is refused and costs its
    /// sender nothing. The view of a TC may be void, that of its high QC may not.
    #[test]
    fn a_void_certificate_is_no_fault_of_its_sender() {
        use crate::view_cert::{ViewCertBody, ViewCertRefusal, decode_view_cert};
        let range = n42_consensus::void_views::TEST_RANGE;
        n42_consensus::void_views::set(range).unwrap();
        let (l, f) = (range.after, range.through);
        let set = set();
        let qc = |view| H2QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(9),
            aggregate_signature: vec![1; 96],
            signers_bitmap: vec![4, 0, 0x0f],
        };
        for (view, void) in [(l, false), (l + 1, true), (f, true), (f + 1, false)] {
            let tc = |high| {
                encode_h2_tc(&H2TimeoutCertificate {
                    view: f + 9,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![4, 0, 0x0f],
                    high_qc: qc(high),
                })
                .unwrap()
            };
            for (kind, cert) in [
                (1, encode_h2_qc(&qc(view)).unwrap()),
                (2, encode_h2_qc(&qc(view)).unwrap()),
                (3, tc(view)),
            ] {
                let body = signed_body(1, f, kind, B256::ZERO, cert.clone());
                let report = check_report(identity(), &set, Some(0), NONCE, &body, T1);
                let refusal = report.err();
                assert_eq!(
                    refusal == Some(ReportRefusal::VoidView(view)),
                    void,
                    "kind {kind}, {view}"
                );
                assert_eq!(refusal.is_some_and(ReportRefusal::penalized), !void);
                let answer = decode_view_cert(&ViewCertBody {
                    kind,
                    changes_hash: B256::ZERO,
                    cert,
                });
                assert_eq!(answer.err() == Some(ViewCertRefusal::VoidView(view)), void);
            }
        }
        assert_eq!(refuse_void_view(l), Ok(()));
        let tc_of_void = H2TimeoutCertificate {
            view: f,
            aggregate_signature: vec![1; 96],
            signers_bitmap: vec![4, 0, 0x0f],
            high_qc: qc(l),
        };
        assert_eq!(
            canonical_tc(&encode_h2_tc(&tc_of_void).unwrap()),
            Ok(tc_of_void)
        );
    }

    // ------------------------------------------------------------ jc_ssz

    #[test]
    fn jc_wire_round_trips_and_groups_by_view() {
        let one_view = jc(&[(3, 41), (0, 41)]);
        assert_eq!(one_view.groups, vec![(41, vec![0, 3])]);
        let bytes = one_view.encode();
        assert_eq!(bytes.len(), 112);
        assert_eq!(WireJoinCertificate::decode(&bytes, 4).unwrap(), one_view);
        assert_eq!((one_view.view(), one_view.enter()), (40, 41));

        let mixed = jc(&[(3, 43), (1, 41)]);
        assert_eq!(mixed.groups, vec![(41, vec![1]), (43, vec![3])]);
        let bytes = mixed.encode();
        assert_eq!(bytes.len(), 122);
        // Byte layout: g, then (view, count, signers) per group, then the
        // aggregate.
        assert_eq!(&bytes[..2], &2u16.to_le_bytes());
        assert_eq!(&bytes[2..10], &41u64.to_le_bytes());
        assert_eq!(&bytes[10..14], &[1, 0, 1, 0]);
        assert_eq!(&bytes[14..22], &43u64.to_le_bytes());
        assert_eq!(&bytes[22..26], &[1, 0, 3, 0]);
        assert_eq!(WireJoinCertificate::decode(&bytes, 4).unwrap(), mixed);
        assert!(mixed.verify(identity(), &set()));
        // A repeated (signer, view) cannot be carried.
        assert!(WireJoinCertificate::from_engine(&engine_jc(&[(1, 41), (1, 41)])).is_none());
    }

    #[test]
    fn jc_decode_refuses_every_non_canonical_form() {
        let good = jc(&[(1, 41), (3, 43)]);
        let agg = good.aggregate;
        let enc = |groups: Vec<(u64, Vec<u16>)>| {
            WireJoinCertificate {
                groups,
                aggregate: agg,
            }
            .encode()
        };
        let decode = |bytes: &[u8]| WireJoinCertificate::decode(bytes, 4);
        let cases: Vec<(Vec<u8>, JcRefusal)> = vec![
            (enc(vec![]), JcRefusal::NoGroup),
            (
                enc(vec![(41, vec![1, 3]), (43, vec![])]),
                JcRefusal::EmptyGroup,
            ),
            (
                enc(vec![(43, vec![3]), (41, vec![1])]),
                JcRefusal::ViewOrder,
            ),
            (enc(vec![(41, vec![3, 1])]), JcRefusal::SignerOrder),
            (
                enc(vec![(41, vec![1]), (43, vec![1])]),
                JcRefusal::Duplicate,
            ),
            (enc(vec![(41, vec![1])]), JcRefusal::Count),
            (enc(vec![(41, vec![1, 2, 3])]), JcRefusal::Count),
            (enc(vec![(41, vec![0, 4])]), JcRefusal::NonMember),
            (enc(vec![(0, vec![0, 3])]), JcRefusal::ViewZero),
        ];
        for (bytes, want) in cases {
            assert_eq!(decode(&bytes).unwrap_err(), want);
        }
        let bytes = good.encode();
        assert_eq!(
            decode(&bytes[..bytes.len() - 1]).unwrap_err(),
            JcRefusal::Length
        );
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(decode(&long).unwrap_err(), JcRefusal::Length);
        assert_eq!(decode(&[]).unwrap_err(), JcRefusal::Length);
    }

    #[test]
    fn jc_aggregate_is_over_each_entrys_own_view() {
        // sk_3's part signed at 42 instead of 43.
        let mut bad = jc(&[(1, 41), (3, 42)]);
        bad.groups[1].0 = 43;
        assert!(!bad.verify(identity(), &set()));
        // One message for every group does not verify either.
        let mut flat = jc(&[(1, 41), (3, 41)]);
        flat.groups = vec![(41, vec![1]), (43, vec![3])];
        assert!(!flat.verify(identity(), &set()));
    }

    // ------------------------------------------------------------ responder

    #[test]
    fn responder_body_is_accepted_for_every_kind() {
        let set = set();
        let nonce = fresh_nonce();
        let genesis = qc_candidate(&QuorumCertificate::genesis(), false);
        assert_eq!(genesis.cert.len(), 52);
        let cases = [
            (qc_candidate(&vote_qc(40), false), 40, 41),
            (qc_candidate(&commit_qc(41), true), 41, 42),
            (tc_candidate(&tc(42, vote_qc(40)), T1), 42, 43),
            (tc_candidate(&tc(3, QuorumCertificate::genesis()), T1), 3, 4),
            (ReportCandidate::jc(&jc(&[(1, 44), (3, 46)])), 43, 44),
            (genesis, 0, 1),
        ];
        for (candidate, view, enter) in cases {
            let kind = candidate.kind;
            let body = report(2, 100, candidate, nonce);
            let counted = check_report(identity(), &set, Some(0), nonce, &body, T1)
                .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
            assert_eq!((counted.member, counted.cert_view), (2, view));
            assert_eq!(
                (counted.enter, counted.v_m, counted.kind),
                (enter, enter, kind)
            );
            // The body re-encodes byte for byte.
            assert_eq!(ViewReport::decode(&body).unwrap().encode(), body);
            // Another round's nonce: the signature no longer verifies.
            assert_eq!(
                check_report(identity(), &set, Some(0), fresh_nonce(), &body, T1).unwrap_err(),
                ReportRefusal::Signature
            );
        }
    }

    #[test]
    fn responder_reports_the_max_enter_certificate() {
        let rule = t8();
        // The spec's three responder cases (tenure 8, epoch 200, view 48).
        let tc40 = tc_candidate(&tc(40, vote_qc(39)), rule);
        assert_eq!(tc40.enter, 48);
        // max_enter_is_not_max_view: TC(40) enters 48, QC(41) 42.
        let qc41 = qc_candidate(&vote_qc(41), false);
        assert_eq!(
            pick_report_certificate([qc41.clone(), tc40.clone()]).unwrap(),
            tc40
        );
        // same_view_qc_and_tc: QC(40) enters 41, TC(40) 48.
        let qc40 = qc_candidate(&vote_qc(40), false);
        assert_eq!(
            pick_report_certificate([qc40.clone(), tc40.clone()]).unwrap(),
            tc40
        );
        // enter_tie_goes_to_the_higher_view: TC(40) and QC(47) both enter 48.
        let qc47 = qc_candidate(&vote_qc(47), false);
        assert_eq!(qc47.enter, 48);
        assert_eq!(
            pick_report_certificate([tc40.clone(), qc47.clone()]).unwrap(),
            qc47
        );
        // An enter and view tie: QC, then TC, then JC.
        let tc_t1 = tc_candidate(&tc(40, vote_qc(39)), T1);
        let jc40 = ReportCandidate::jc(&jc(&[(1, 41), (3, 41)]));
        assert_eq!((jc40.view, jc40.enter), (40, 41));
        assert_eq!(
            pick_report_certificate([jc40.clone(), tc_t1.clone(), qc40.clone()]).unwrap(),
            qc40
        );
        assert_eq!(
            pick_report_certificate([jc40.clone(), tc_t1.clone()]).unwrap(),
            tc_t1
        );
        // A JC above every other certificate is reported.
        let jc45 = ReportCandidate::jc(&jc(&[(1, 46), (3, 47)]));
        assert_eq!(
            pick_report_certificate([qc41.clone(), jc45.clone()]).unwrap(),
            jc45
        );
        // Only the genesis QC: it is sent. Nothing: nothing.
        let genesis = qc_candidate(&QuorumCertificate::genesis(), false);
        assert_eq!(pick_report_certificate([genesis]).unwrap().view, 0);
        assert_eq!(pick_report_certificate([]), None);
        // A TC whose HighQC is not below it is never offered.
        let bad = H2TimeoutCertificate {
            high_qc: quorum_certificate_to_h2(&vote_qc(40)).unwrap(),
            ..timeout_certificate_to_h2(&tc(40, vote_qc(39))).unwrap()
        };
        assert_eq!(ReportCandidate::tc(&bad, B256::ZERO, rule), None);

        // The reported TC(40) at view 48 is accepted under the tenure-8 rule
        // with v_m 48, and refused under tenure 1.
        let body = report(1, 48, tc40, NONCE);
        let counted = check_report(identity(), &set(), Some(0), NONCE, &body, rule).unwrap();
        assert_eq!((counted.v_m, counted.enter), (48, 48));
        assert_eq!(
            check_report(identity(), &set(), Some(0), NONCE, &body, T1).unwrap_err(),
            ReportRefusal::Bound
        );
    }

    #[test]
    fn v_m_is_the_lower_of_view_and_enter() {
        assert_eq!(report_v_m(50, 41), 41);
        assert_eq!(report_v_m(41, 41), 41);
        // A node that adopted a late QC above the view it is in.
        assert_eq!(report_v_m(30, 41), 30);
        assert_eq!(report_v_m(0, 1), 0);
        assert_eq!(report_v_m(5, 1), 1);
        assert_eq!(report_v_m(u64::MAX, u64::MAX), u64::MAX);
        let nonce = fresh_nonce();
        let body = report(1, 30, qc_candidate(&vote_qc(40), false), nonce);
        let decoded = ViewReport::decode(&body).unwrap();
        assert_eq!(decoded.v_m, 30);
        assert!(check_report(identity(), &set(), None, nonce, &body, T1).is_ok());
        // A TC at tenure 8 reports v_m = VAT(t) when the view is above it.
        let body = report(1, 60, tc_candidate(&tc(40, vote_qc(39)), t8()), nonce);
        assert_eq!(ViewReport::decode(&body).unwrap().v_m, 48);
    }

    #[test]
    fn enter_rule_matches_the_spec_tables() {
        let rule = t8();
        // VAT at T8/E200: window starts, the epoch clamp at 201.
        for (t, vat) in [
            (1, 8),
            (7, 8),
            (8, 16),
            (9, 16),
            (40, 48),
            (199, 200),
            (200, 201),
        ] {
            assert_eq!(rule.vat(t), vat, "VAT({t})");
        }
        assert_eq!(rule.enter(ReportCertKind::VoteQc, 40), 41);
        assert_eq!(rule.enter(ReportCertKind::CommitQc, 40), 41);
        assert_eq!(rule.enter(ReportCertKind::Tc, 40), 48);
        assert_eq!(rule.enter(ReportCertKind::Jc, 42), 43);
        // Floors: VAT(N0); a genesis-only round gives VAT(1).
        assert_eq!(T1.floor(41), 42);
        assert_eq!(T1.floor(1), 2);
        assert_eq!(T1.floor(0), 2);
        assert_eq!(rule.floor(41_001), 41_008);
        assert_eq!(rule.floor(41_008), 41_016);
        assert_eq!(rule.floor(16), 24);
        assert_eq!(rule.floor(1), 8);
    }

    // ------------------------------------------------------------ limiter

    fn peers(n: usize) -> Vec<PeerId> {
        (0..n).map(|_| PeerId::random()).collect()
    }

    #[test]
    fn serve_limiter_answers_any_peer_once_a_second() {
        let mut limiter = ServeLimiter::default();
        let (a, b) = (PeerId::random(), PeerId::random());
        let t0 = Instant::now();
        // A stranger is answered (not "members only").
        assert!(limiter.admit(a, false, t0));
        assert!(!limiter.admit(a, false, t0 + Duration::from_millis(999)));
        assert!(limiter.admit(b, false, t0 + Duration::from_millis(10)));
        assert!(limiter.admit(a, false, t0 + Duration::from_secs(1)));
        assert!(!limiter.admit(a, false, t0 + Duration::from_millis(1500)));
        // A member likewise, once per second.
        let m = PeerId::random();
        assert!(limiter.admit(m, true, t0));
        assert!(!limiter.admit(m, true, t0 + Duration::from_millis(999)));
        assert!(limiter.admit(m, true, t0 + Duration::from_secs(1)));
        // A stranger that becomes known keeps its last answer time.
        assert!(!limiter.admit(b, true, t0 + Duration::from_millis(500)));
        assert!(limiter.admit(b, true, t0 + Duration::from_millis(1010)));
    }

    #[test]
    fn serve_limiter_never_evicts_members_for_strangers() {
        let mut limiter = ServeLimiter::with_capacity(VIEW_REPORT_SERVE_INTERVAL, 16);
        let members = peers(5);
        let t0 = Instant::now();
        for m in &members {
            assert!(limiter.admit(*m, true, t0));
        }
        // A flood of minted peer ids inside the same second: every one is
        // answered (the oldest stranger is evicted to make room), and the
        // map stays bounded.
        for (i, stranger) in peers(1_000).into_iter().enumerate() {
            let now = t0 + Duration::from_micros(i as u64);
            assert!(limiter.admit(stranger, false, now));
            assert!(limiter.strangers_tracked() <= 16);
        }
        // The members are still tracked: inside the second they are not
        // answered twice, and they are answered after it.
        assert_eq!(limiter.members_tracked(), 5);
        for m in &members {
            assert!(!limiter.admit(*m, true, t0 + Duration::from_millis(900)));
            assert!(limiter.admit(*m, true, t0 + Duration::from_secs(1)));
        }
    }

    #[test]
    fn serve_limiter_evicts_the_oldest_stranger_when_full() {
        let mut limiter = ServeLimiter::with_capacity(VIEW_REPORT_SERVE_INTERVAL, 3);
        let s = peers(5);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(limiter.admit(s[0], false, at(0)));
        assert!(limiter.admit(s[1], false, at(10)));
        assert!(limiter.admit(s[2], false, at(20)));
        // Full and all recent: s[0], the oldest, is evicted for s[3].
        assert!(limiter.admit(s[3], false, at(30)));
        assert_eq!(limiter.strangers_tracked(), 3);
        // s[0] is forgotten, so it is answered again (an evicted stranger
        // may get one extra reply; a stranger is never refused for room).
        assert!(limiter.admit(s[0], false, at(40)));
        // That evicted s[1], the oldest now; s[2] is still limited.
        assert!(!limiter.admit(s[2], false, at(50)));
        assert!(limiter.admit(s[1], false, at(60)));
        // s[2] was evicted by s[1]; s[3] and s[0] remain limited.
        assert!(!limiter.admit(s[3], false, at(70)));
        assert!(!limiter.admit(s[0], false, at(70)));
    }

    #[test]
    fn serve_limiter_prunes_stale_strangers_first() {
        let mut limiter = ServeLimiter::with_capacity(VIEW_REPORT_SERVE_INTERVAL, 3);
        let s = peers(5);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(limiter.admit(s[0], false, at(0)));
        assert!(limiter.admit(s[1], false, at(10)));
        assert!(limiter.admit(s[2], false, at(900)));
        // At 1,005 ms s[0] is stale: it is pruned, and s[1] and s[2] stay.
        assert!(limiter.admit(s[3], false, at(1_005)));
        assert_eq!(limiter.strangers_tracked(), 3);
        assert!(!limiter.admit(s[1], false, at(1_006)));
        assert!(!limiter.admit(s[2], false, at(1_006)));
        // Long after, every entry is stale: one new stranger leaves one entry.
        assert!(limiter.admit(s[4], false, at(5_000)));
        assert_eq!(limiter.strangers_tracked(), 1);
    }

    fn serve_queue(max_stranger_pending: usize) -> ServeQueue<u32> {
        ServeQueue::new(
            ServeLimiter::default(),
            max_stranger_pending,
            ServeQueue::<u32>::PENDING_FOR,
        )
    }

    #[test]
    fn serve_queue_members_are_queued_when_the_stranger_bound_is_full() {
        let mut queue = serve_queue(4);
        let t0 = Instant::now();
        for (i, s) in peers(4).into_iter().enumerate() {
            assert!(queue.offer(s, false, i as u32, t0).is_ok());
        }
        assert_eq!(queue.strangers_pending(), 4);
        // The stranger bound is full: one more stranger is refused.
        let extra = PeerId::random();
        assert_eq!(
            queue.offer(extra, false, 99, t0).unwrap_err(),
            (ServeRefusal::StrangerQueueFull, 99)
        );
        // Members are queued regardless, and do not count against it.
        let members = peers(32);
        for (i, m) in members.iter().enumerate() {
            assert!(queue.offer(*m, true, 100 + i as u32, t0).is_ok());
        }
        assert_eq!(queue.strangers_pending(), 4);
        assert_eq!(queue.pending(), 36);
        // A member is still limited per peer, never refused for room.
        assert_eq!(
            queue.offer(members[0], true, 7, t0).unwrap_err(),
            (ServeRefusal::RateLimited, 7)
        );
        // Answering members frees no stranger room; answering a stranger does.
        let member_ids: Vec<u64> = (4..36).collect();
        for id in member_ids {
            assert!(queue.take(id).is_some());
        }
        assert_eq!(queue.strangers_pending(), 4);
        assert_eq!(queue.take(0), Some(0));
        assert_eq!(queue.strangers_pending(), 3);
    }

    #[test]
    fn serve_queue_does_not_charge_a_dropped_stranger() {
        let mut queue = serve_queue(1);
        let t0 = Instant::now();
        let (a, b) = (PeerId::random(), PeerId::random());
        let id_a = queue.offer(a, false, 1, t0).unwrap();
        // b is dropped for room ...
        assert_eq!(
            queue.offer(b, false, 2, t0).unwrap_err(),
            (ServeRefusal::StrangerQueueFull, 2)
        );
        // ... and was not charged: once room frees up inside the same
        // interval, b is queued (a charged b would be rate limited).
        assert_eq!(queue.take(id_a), Some(1));
        let soon = t0 + Duration::from_millis(1);
        let id_b = queue.offer(b, false, 3, soon).unwrap();
        assert_eq!(queue.take(id_b), Some(3));
        // a, by contrast, was charged when queued: it is rate limited.
        assert_eq!(
            queue.offer(a, false, 4, soon).unwrap_err(),
            (ServeRefusal::RateLimited, 4)
        );
    }

    #[test]
    fn serve_queue_expired_strangers_free_the_bound() {
        let mut queue = serve_queue(1);
        let t0 = Instant::now();
        assert!(queue.offer(PeerId::random(), false, 1, t0).is_ok());
        assert!(queue.offer(PeerId::random(), false, 2, t0).is_err());
        let later = t0 + ServeQueue::<u32>::PENDING_FOR;
        assert!(queue.offer(PeerId::random(), false, 3, later).is_ok());
        assert_eq!(queue.strangers_pending(), 1);
        assert_eq!(queue.pending(), 1);
    }

    // ------------------------------------------------------------ checks

    #[test]
    fn checks_run_in_order_1_to_5() {
        let set = set();
        let check = |body: &[u8]| check_report(identity(), &set, Some(0), NONCE, body, T1);
        let qc40 = encode_h2_qc(&quorum_certificate_to_h2(&vote_qc(40)).unwrap()).unwrap();
        // Fails 5 only.
        let bound = signed_body(1, 42, 1, B256::ZERO, qc40.clone());
        assert_eq!(check(&bound).unwrap_err(), ReportRefusal::Bound);
        // Fails 4 (unknown kind) and 5: check 4.
        let kind = signed_body(1, 42, 9, B256::ZERO, qc40.clone());
        assert_eq!(check(&kind).unwrap_err(), ReportRefusal::Kind);
        // Fails 4 (changes_hash, kind 1) and 5: check 4.
        let changes = signed_body(1, 42, 1, B256::repeat_byte(1), qc40.clone());
        assert_eq!(check(&changes).unwrap_err(), ReportRefusal::Changes);
        // Fails 3, 4 and 5: check 3.
        let mut forged = ViewReport::decode(&kind).unwrap();
        forged.signature = ViewReport::decode(&bound).unwrap().signature;
        assert_eq!(
            check(&forged.encode()).unwrap_err(),
            ReportRefusal::Signature
        );
        // Fails 2 (this node), 3, 4 and 5: check 2.
        let mut own = forged.clone();
        own.member = 0;
        assert_eq!(check(&own.encode()).unwrap_err(), ReportRefusal::OwnIndex);
        let mut outsider = forged.clone();
        outsider.member = 4;
        assert_eq!(
            check(&outsider.encode()).unwrap_err(),
            ReportRefusal::Member
        );
        // Fails 1 (version) and everything after: check 1.
        let mut version = outsider.encode();
        version[0] = 2;
        assert_eq!(check(&version).unwrap_err(), ReportRefusal::Version);
        // Check 1's own order: the cap before anything is read.
        let mut over = version.clone();
        over.resize(REPORT_CAP + 1, 0);
        assert_eq!(check(&over).unwrap_err(), ReportRefusal::Cap);
    }

    #[test]
    fn refusals_check_ids_and_penalties() {
        let set = set();
        let nonce = fresh_nonce();
        let good = report(1, 41, qc_candidate(&vote_qc(40), false), nonce);
        let check = |body: &[u8]| check_report(identity(), &set, Some(0), nonce, body, T1);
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
        // A body exactly at the cap gets past the cap check.
        assert_ne!(check(&vec![1; REPORT_CAP]).unwrap_err(), ReportRefusal::Cap);
        // Check 2: not a member, and this node itself.
        let outsider = build_report(4, 41, qc_candidate(&vote_qc(40), false), nonce, signer(4));
        assert_eq!(
            check(&outsider.unwrap()).unwrap_err(),
            ReportRefusal::Member
        );
        let own = report(0, 41, qc_candidate(&vote_qc(40), false), nonce);
        assert_eq!(check(&own).unwrap_err(), ReportRefusal::OwnIndex);
        // Check 3: signed by another member; the kind byte is signed.
        let forged = build_report(1, 41, qc_candidate(&vote_qc(40), false), nonce, signer(2));
        assert_eq!(
            check(&forged.unwrap()).unwrap_err(),
            ReportRefusal::Signature
        );
        let mut kind = good.clone();
        kind[13] = 5;
        assert_eq!(check(&kind).unwrap_err(), ReportRefusal::Signature);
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
        // Check 4, kind 4: a non-zero changes_hash, a JC decode refusal, a
        // bad aggregate.
        let check_n = |body: &[u8]| check_report(identity(), &set, Some(0), NONCE, body, T1);
        let jc_good = jc(&[(1, 41), (3, 43)]);
        let jc_changes = signed_body(2, 41, 4, B256::repeat_byte(7), jc_good.encode());
        assert_eq!(check_n(&jc_changes).unwrap_err(), ReportRefusal::Changes);
        let jc_short = signed_body(
            2,
            41,
            4,
            B256::ZERO,
            jc(&[(1, 41), (3, 41)]).encode()[..50].to_vec(),
        );
        assert_eq!(
            check_n(&jc_short).unwrap_err(),
            ReportRefusal::Jc(JcRefusal::Length)
        );
        let mut jc_bad = jc_good.clone();
        jc_bad.aggregate = jc(&[(1, 41), (3, 42)]).aggregate;
        let jc_bad = signed_body(2, 41, 4, B256::ZERO, jc_bad.encode());
        assert_eq!(check_n(&jc_bad).unwrap_err(), ReportRefusal::JcAggregate);
        // Check 5 on a JC: min(view_i) = 41 < 42.
        let jc_bound = signed_body(2, 42, 4, B256::ZERO, jc_good.encode());
        assert_eq!(check_n(&jc_bound).unwrap_err(), ReportRefusal::Bound);
        let jc_ok = signed_body(2, 41, 4, B256::ZERO, jc_good.encode());
        let counted = check_n(&jc_ok).unwrap();
        assert_eq!((counted.cert_view, counted.enter), (40, 41));
        // A TC of view 0 (its HighQC cannot be below it).
        let tc0 = tc(0, QuorumCertificate::genesis());
        let tc0 = encode_h2_tc(&timeout_certificate_to_h2(&tc0).unwrap()).unwrap();
        let tc0 = signed_body(3, 1, 3, B256::ZERO, tc0);
        assert_eq!(check_n(&tc0).unwrap_err(), ReportRefusal::TcHighQc);

        for (refusal, penalized, id) in [
            (ReportRefusal::Cap, true, "over_cap"),
            (ReportRefusal::Truncated, true, "body_length"),
            (ReportRefusal::Version, true, "version"),
            (ReportRefusal::Trailing, true, "body_length"),
            (ReportRefusal::Member, false, "non_member"),
            (ReportRefusal::OwnIndex, false, "non_member"),
            (ReportRefusal::Signature, true, "signature"),
            (ReportRefusal::Kind, true, "unknown_kind"),
            (ReportRefusal::Changes, true, "changes_hash"),
            (ReportRefusal::CertDecode, true, "cert_encoding"),
            (ReportRefusal::VoidView(7), false, "void_view"),
            (ReportRefusal::QcAggregate, true, "qc_aggregate"),
            (ReportRefusal::TcHighQc, true, "tc_high_qc"),
            (ReportRefusal::TcAggregate, true, "tc_aggregate"),
            (ReportRefusal::Jc(JcRefusal::Length), true, "jc_length"),
            (ReportRefusal::Jc(JcRefusal::NoGroup), true, "jc_no_group"),
            (
                ReportRefusal::Jc(JcRefusal::EmptyGroup),
                true,
                "jc_empty_group",
            ),
            (
                ReportRefusal::Jc(JcRefusal::ViewOrder),
                true,
                "jc_view_order",
            ),
            (
                ReportRefusal::Jc(JcRefusal::SignerOrder),
                true,
                "jc_signer_order",
            ),
            (
                ReportRefusal::Jc(JcRefusal::Duplicate),
                true,
                "jc_duplicate",
            ),
            (ReportRefusal::Jc(JcRefusal::Count), true, "jc_count"),
            (
                ReportRefusal::Jc(JcRefusal::NonMember),
                true,
                "jc_non_member",
            ),
            (ReportRefusal::Jc(JcRefusal::ViewZero), true, "jc_view_zero"),
            (ReportRefusal::JcAggregate, true, "jc_aggregate"),
            (ReportRefusal::Bound, false, "bound"),
        ] {
            assert_eq!(refusal.penalized(), penalized, "{refusal}");
            assert_eq!(refusal.check_id(), id, "{refusal}");
        }
    }

    // ------------------------------------------------------------ rounds

    #[test]
    fn rounds_need_2f_plus_1_distinct_other_members_of_one_round() {
        // n = 4, f = 1: 3 others are needed, which is everyone but this node.
        let mut rounds = ViewReportRounds::new(0, 4, 1, T1);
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
            rounds.record(first, 1, 10, 11),
            RecordOutcome::Counted { count: 1 }
        );
        // The same member again does not count twice.
        assert_eq!(
            rounds.record(first, 1, 12, 13),
            RecordOutcome::Counted { count: 1 }
        );
        // Self and non-members never count.
        assert_eq!(rounds.record(first, 0, 99, 100), RecordOutcome::NotCounted);
        assert_eq!(rounds.record(first, 4, 99, 100), RecordOutcome::NotCounted);
        assert_eq!(
            rounds.record(first, 2, 11, 12),
            RecordOutcome::Counted { count: 2 }
        );

        // A new round discards the first: its replies are stale now, and
        // counts never combine across rounds.
        let second = fresh_nonce();
        rounds.start_round(second, t0 + VIEW_REPORT_ROUND_INTERVAL);
        assert_eq!(rounds.record(first, 3, 50, 51), RecordOutcome::Stale);
        assert_eq!(
            rounds.record(second, 3, 20, 21),
            RecordOutcome::Counted { count: 1 }
        );
        assert_eq!(
            rounds.record(second, 1, 21, 22),
            RecordOutcome::Counted { count: 2 }
        );
        let floor = ViewReportFloor {
            w0: 21,
            n0: 22,
            floor: 23,
            members: 3,
        };
        assert_eq!(
            rounds.record(second, 2, 7, 8),
            RecordOutcome::Completed(floor)
        );
        assert_eq!(rounds.outcome(), Some(floor));
        assert_eq!(
            floor_log_line(&floor),
            "journal missing, vote floor 23 (W0 from 3 members)"
        );
        // Final: nothing changes it, and no round starts.
        assert_eq!(
            rounds.record(second, 3, 1000, 1001),
            RecordOutcome::AlreadyComplete
        );
        assert_eq!(rounds.start_round(fresh_nonce(), t0), None);
        assert_eq!(rounds.next_round_at(t0), None);
        assert_eq!(rounds.rounds_started(), 2);
    }

    #[test]
    fn the_floor_is_vat_of_n0_not_w0_plus_2() {
        // Tenure 8: the gov5 counterexample. c1 and c3 report TC(9), which
        // enters 16, x the genesis QC. W0 = 9, N0 = 16, floor VAT(16) = 24.
        let mut rounds = ViewReportRounds::new(0, 5, 1, t8());
        let nonce = fresh_nonce();
        rounds.start_round(nonce, Instant::now());
        rounds.record(nonce, 1, 9, t8().vat(9));
        rounds.record(nonce, 3, 9, t8().vat(9));
        assert_eq!(
            rounds.record(nonce, 4, 0, 1),
            RecordOutcome::Completed(ViewReportFloor {
                w0: 9,
                n0: 16,
                floor: 24,
                members: 3
            })
        );
        // The second shape: TC(9) entering 16 reached only the wiped key;
        // the responders hold QC(8), entering 9: floor VAT(9) = 16, not 10.
        let mut rounds = ViewReportRounds::new(0, 5, 1, t8());
        rounds.start_round(nonce, Instant::now());
        for member in 1..4 {
            rounds.record(nonce, member, 8, 9);
        }
        assert_eq!(rounds.outcome().unwrap().floor, 16);
    }

    #[test]
    fn genesis_only_round_gives_floor_2() {
        // n = 7, f = 2: 5 others.
        let mut rounds = ViewReportRounds::new(6, 7, 2, T1);
        let nonce = fresh_nonce();
        assert_eq!(rounds.start_round(nonce, Instant::now()).unwrap().len(), 6);
        for member in 0..4 {
            assert!(matches!(
                rounds.record(nonce, member, 0, 1),
                RecordOutcome::Counted { .. }
            ));
        }
        assert_eq!(
            rounds.record(nonce, 4, 0, 1),
            RecordOutcome::Completed(ViewReportFloor {
                w0: 0,
                n0: 1,
                floor: 2,
                members: 5
            })
        );
        rounds.reset();
        assert_eq!(rounds.outcome(), None);
        assert_eq!(rounds.record(nonce, 5, 0, 1), RecordOutcome::Stale);
    }

    /// n = 7, tenure 8. TC(9) reached only the member that collects: it signed in 16 and
    /// the others are in 9 at most. Whichever four signed that TC with it, whichever two
    /// answer with the genesis QC only and whoever does not answer: the floor is 16.
    #[test]
    fn the_floor_covers_a_member_one_certificate_ahead_of_the_others() {
        const OTHERS: u32 = 6;
        let signed = t8().vat(9);
        assert_eq!(signed, 16);
        let sets = |size: u32| (0u32..1 << OTHERS).filter(move |set| set.count_ones() == size);
        let mut rounds_run = 0;
        for signers in sets(4) {
            for low in sets(2) {
                for silent in 1..=OTHERS {
                    let mut rounds = ViewReportRounds::new(0, 7, 2, t8());
                    let nonce = fresh_nonce();
                    rounds.start_round(nonce, Instant::now());
                    for member in (1..=OTHERS).filter(|member| *member != silent) {
                        // Who signed in 9 holds what led there, QC(8).
                        let of = |set: u32| set & (1 << (member - 1)) != 0;
                        let (view, enter) = match of(signers) && !of(low) {
                            true => (8, 9),
                            false => (0, 1),
                        };
                        rounds.record(nonce, member, view, enter);
                    }
                    let floor = rounds.outcome().expect("five others answered").floor;
                    assert_eq!(floor, signed, "{signers:b} {low:b} {silent}");
                    rounds_run += 1;
                }
            }
        }
        assert_eq!(rounds_run, 15 * 15 * 6);
    }

    #[test]
    fn no_round_means_stale() {
        let mut rounds = ViewReportRounds::new(0, 4, 1, T1);
        assert_eq!(rounds.record(fresh_nonce(), 1, 3, 4), RecordOutcome::Stale);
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
