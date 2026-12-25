//! Static header validity on a Profile-1 chain (mixed production standard
//! B1-B4, B8-B14, A23, AM4, AM24), checked against the parent header.
//!
//! [`validate_profile1_header`] is the import-time check: it depends only on
//! the header, its parent, the genesis validator set and leader schedule, and
//! an ancestry oracle for the embedded QC, never on the clock. The vote-time
//! clock bound of B4 is [`check_profile1_vote_time`]. The body checks (B6
//! rewards against `withdrawalsRoot`, transactions root) and the deferred
//! execution fields (B13 values, A10) belong to execution and are not here.

use alloy_eips::eip1559::BaseFeeParams;
use alloy_primitives::{Address, B256, U256};
use n42_chainspec::profile1::{
    Profile1ExtraError, Profile1Header, Profile1SealError,
};
use n42_consensus::{LeaderSchedule, ValidatorSet, leader_index};
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_network::h2_wire::decode_h2_qc;

use crate::h2_finality::{H2V4AnchorVerdict, sync_anchor_verdict, verify_h2_v4_sync_anchor};

/// What a Profile-1 header is checked against.
#[derive(Clone, Copy, Debug)]
pub struct Profile1HeaderRules<'a> {
    /// `(chainId, genesisHash)`: the H2-v4 signing identity (A1).
    pub identity: H2V4ChainIdentity,
    /// The genesis validator set (A3, AM5).
    pub validators: &'a ValidatorSet,
    /// Tenure and rotate-on-timeout (A15, A22).
    pub schedule: LeaderSchedule,
    /// `config.hotstuff.gasLimit` (A23).
    pub gas_limit: u64,
    /// The slot grid (A17, AM27): the genesis timestamp G and the slot
    /// length I (`config.hotstuff.blockIntervalMs`).
    pub grid: Profile1SlotGrid,
}

/// How late after its slot start a scheduled proposal still takes that slot
/// (timer jitter); later, the leader waits for the next boundary (A17: the
/// first slot boundary that is not in the past).
pub const PROFILE1_SLOT_START_GRACE_MS: u64 = 1000;

/// The Profile-1 slot grid (A17, AM27): slot `s` starts at `G + s·I`, where
/// `G` is the genesis timestamp (unix seconds) and `I` is
/// `config.hotstuff.blockIntervalMs`. Kept in milliseconds so a slot length
/// that is not a whole number of seconds is still exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile1SlotGrid {
    /// The genesis timestamp G, unix seconds.
    pub genesis_time: u64,
    /// The slot length I, milliseconds; positive.
    pub interval_ms: u64,
}

impl Profile1SlotGrid {
    /// The grid of the chain `config` describes, whose genesis header is
    /// stamped `genesis_time`.
    pub const fn new(genesis_time: u64, interval_ms: u64) -> Self {
        Self { genesis_time, interval_ms }
    }

    /// `(time − G)·1000` in milliseconds, or `None` before genesis.
    fn offset_ms(&self, time: u64) -> Option<u128> {
        time.checked_sub(self.genesis_time)
            .map(|offset| u128::from(offset) * 1000)
    }

    /// Whether `time` (unix seconds) is a slot start: `(time − G) mod I = 0`.
    pub fn is_on_grid(&self, time: u64) -> bool {
        self.interval_ms > 0
            && self
                .offset_ms(time)
                .is_some_and(|offset| offset.is_multiple_of(u128::from(self.interval_ms)))
    }

    /// The slot that starts at `time`, when `time` is on the grid.
    pub fn slot_of(&self, time: u64) -> Option<u64> {
        if !self.is_on_grid(time) {
            return None;
        }
        u64::try_from(self.offset_ms(time)? / u128::from(self.interval_ms)).ok()
    }

    /// The start of slot `slot`, `G + slot·I`, in unix milliseconds.
    pub fn slot_start_ms(&self, slot: u64) -> u128 {
        u128::from(self.genesis_time) * 1000 + u128::from(slot) * u128::from(self.interval_ms)
    }

    /// The start of slot `slot` in unix seconds, when it is a whole second.
    pub fn slot_start(&self, slot: u64) -> Option<u64> {
        let ms = self.slot_start_ms(slot);
        ms.is_multiple_of(1000).then(|| u64::try_from(ms / 1000).ok()).flatten()
    }

    /// A17: the slot a leader holding a parent stamped `parent_time`
    /// proposes in at `now_ms` (unix milliseconds): the first slot after the
    /// parent's that is not in the past,
    /// `max(sP + 1, ceil((now − G)/I))`. A parent off the grid (genesis is
    /// slot 0 by definition) counts as the slot it falls in.
    pub fn proposal_slot(&self, parent_time: u64, now_ms: u128) -> u64 {
        let interval = u128::from(self.interval_ms.max(1));
        let parent_slot = self.offset_ms(parent_time).map_or(0, |offset| offset / interval);
        let genesis_ms = u128::from(self.genesis_time) * 1000;
        let now_slot = now_ms.saturating_sub(genesis_ms).div_ceil(interval);
        let slot = (parent_slot + 1).max(now_slot);
        u64::try_from(slot).unwrap_or(u64::MAX)
    }

    /// The first slot at or after `slot` whose start is a whole second (a
    /// header time is in seconds). With I a whole number of seconds that is
    /// `slot` itself.
    fn stampable(&self, mut slot: u64) -> u64 {
        for _ in 0..1000 {
            if self.slot_start(slot).is_some() {
                break;
            }
            slot = slot.saturating_add(1);
        }
        slot
    }

    /// A17 (AM27): the slot a leader holding a parent stamped `parent_time`
    /// proposes in, and its start. `scheduled` is a stamp chosen earlier
    /// (when the build was scheduled for a slot boundary); it is kept when it
    /// is on the grid, after the parent's slot, and `now_ms` is at most
    /// [`PROFILE1_SLOT_START_GRACE_MS`] past its start, so a build timer
    /// firing a few milliseconds after the boundary keeps the slot it was
    /// armed for instead of skipping to the next. Otherwise the slot is
    /// [`Self::proposal_slot`]. Returns `(stamp, start_ms)`: the leader
    /// publishes no earlier than `start_ms` and stamps `stamp = start_ms/1000`.
    pub fn plan_proposal(
        &self,
        parent_time: u64,
        scheduled: Option<u64>,
        now_ms: u128,
    ) -> (u64, u128) {
        let parent_slot = self.offset_ms(parent_time).map_or(0, |offset| {
            u64::try_from(offset / u128::from(self.interval_ms.max(1))).unwrap_or(u64::MAX)
        });
        let kept = scheduled.and_then(|time| self.slot_of(time)).filter(|&slot| {
            slot > parent_slot
                && now_ms
                    <= self.slot_start_ms(slot)
                        + u128::from(PROFILE1_SLOT_START_GRACE_MS.min(self.interval_ms))
        });
        let slot = self.stampable(kept.unwrap_or_else(|| self.proposal_slot(parent_time, now_ms)));
        let start_ms = self.slot_start_ms(slot);
        let stamp = u64::try_from(start_ms / 1000).unwrap_or(u64::MAX);
        (stamp, start_ms)
    }
}

/// Why a Profile-1 header is invalid. The rule id is the standard's.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Profile1HeaderInvalid {
    #[error("profile 1 (B1): invalid header extraData: {0}")]
    Extra(Profile1ExtraError),
    #[error("profile 1 (B1): invalid header QC: {0}")]
    Qc(String),
    #[error("profile 1 (B2): invalid seal: {0}")]
    Seal(Profile1SealError),
    #[error("profile 1 (B3): coinbase {coinbase} is not the leader of view {view}, {leader}")]
    Proposer {
        coinbase: Address,
        view: u64,
        leader: Address,
    },
    #[error("profile 1 (B3): difficulty is not zero: {0}")]
    Difficulty(U256),
    #[error("profile 1 (B3): nonce is not zero")]
    Nonce,
    #[error("profile 1 (B3): mixHash is not zero: {0}")]
    MixHash(B256),
    #[error("profile 1 (B3): ommersHash is not zero: {0}")]
    OmmersHash(B256),
    #[error("profile 1 (B4): timestamp before parent: {time} < parent {parent}")]
    TimeBeforeParent { time: u64, parent: u64 },
    #[error("profile 1 (B4, AM27): timestamp {time} is not on the slot grid: (time - genesis {genesis}) mod {interval_ms} ms != 0")]
    TimeOffGrid {
        time: u64,
        genesis: u64,
        interval_ms: u64,
    },
    #[error("profile 1 (B4, AM27): timestamp {time} is not in a later slot than the parent's {parent}: want >= parent + {interval_ms} ms")]
    TimeSameSlot {
        time: u64,
        parent: u64,
        interval_ms: u64,
    },
    #[error("profile 1 (B4): timestamp too far ahead of the local clock: {time} > floor(now) + 2 = {bound}")]
    TimeFuture { time: u64, bound: u64 },
    #[error("profile 1 (B8): requestsHash is missing")]
    RequestsHash(Option<B256>),
    #[error("profile 1 (B9): blob gas fields are not zero: blobGasUsed {used:?}, excessBlobGas {excess:?}")]
    BlobGas {
        used: Option<u64>,
        excess: Option<u64>,
    },
    #[error("profile 1 (B10): slot number {slot:?} is not the block number {number}")]
    SlotNumber { slot: Option<u64>, number: u64 },
    #[error("profile 1 (B13): gasUsed {used} exceeds the parent gasLimit {limit}")]
    GasUsed { used: u64, limit: u64 },
    #[error("profile 1 (B14): baseFee {got:?} is not the EIP-1559 value of the parent, want {want}")]
    BaseFee { got: Option<u64>, want: u64 },
    #[error("profile 1 (A23): gasLimit is not hotstuff.gasLimit: {got}, want {want}")]
    GasLimit { got: u64, want: u64 },
    #[error("profile 1: header does not extend its parent: {0}")]
    Parent(String),
    #[error(
        "profile 1 (AM38 item 6): header view {header_view} is not in (justify view {justify_view}, proposal view {proposal_view}]"
    )]
    HeaderViewBound {
        header_view: u64,
        justify_view: u64,
        proposal_view: u64,
    },
    #[error(
        "profile 1 (AM38 item 6, leader match): header view {header_view} was sealed by leader {header_leader}, proposal view {proposal_view} is led by {proposal_leader}"
    )]
    HeaderLeader {
        header_view: u64,
        header_leader: u32,
        proposal_view: u64,
        proposal_leader: u32,
    },
}

/// What a valid header says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile1HeaderView {
    pub view: u64,
    /// The embedded CommitQC: `(view, block)`, when present.
    pub qc: Option<(u64, B256)>,
    /// The validator that proposed and sealed the header.
    pub leader_index: u32,
}

/// The view a Profile-1 header carries in its extra data; genesis is view 0
/// (block 0 carries no seal: its extra data is empty before AM39 and the
/// 32-byte configDigest after).
pub fn profile1_header_view(header: &Profile1Header) -> Result<u64, Profile1HeaderInvalid> {
    if header.header.number == 0 {
        return Ok(0);
    }
    header
        .extra()
        .map(|extra| extra.view)
        .map_err(Profile1HeaderInvalid::Extra)
}

/// AM38 item 6, the header half of the vote rule:
/// `justify.view < header.view <= proposal.view`. A block re-proposed in a
/// later view keeps its old header and stays votable while its header view
/// is above the new proposal's justify view.
pub fn check_profile1_header_view_bound(
    header_view: u64,
    justify_view: u64,
    proposal_view: u64,
) -> Result<(), Profile1HeaderInvalid> {
    if header_view <= justify_view || header_view > proposal_view {
        return Err(Profile1HeaderInvalid::HeaderViewBound {
            header_view,
            justify_view,
            proposal_view,
        });
    }
    Ok(())
}

/// AM38 item 6 (2026-11-29 clarification), leader match: a proposal in
/// `proposal_view` may carry only a block its own proposer built and sealed,
/// `leader(header.view) == leader(proposal.view)`. B2 binds the seal to
/// `leader(header.view)` and the engine binds the proposal signature to
/// `leader(proposal.view)`; this ties the two together. A leader re-proposing
/// its own block later in its tenure (`header.view < proposal.view`, same
/// leader) passes. `validators` must not be zero.
pub fn check_profile1_header_leader(
    header_view: u64,
    proposal_view: u64,
    validators: u64,
    tenure: u64,
) -> Result<(), Profile1HeaderInvalid> {
    let header_leader = leader_index(header_view, validators, tenure);
    let proposal_leader = leader_index(proposal_view, validators, tenure);
    if header_leader != proposal_leader {
        return Err(Profile1HeaderInvalid::HeaderLeader {
            header_view,
            header_leader,
            proposal_view,
            proposal_leader,
        });
    }
    Ok(())
}

/// The parent fields a Profile-1 header links to: what `header_link` and B13
/// read (the includability draft's stage H gives a block's parent this way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile1ParentLink {
    pub hash: B256,
    pub number: u64,
    pub timestamp: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub base_fee: Option<u64>,
}

impl Profile1ParentLink {
    /// The link fields of `parent`.
    pub fn of(parent: &Profile1Header) -> Self {
        let p = &parent.header;
        Self {
            hash: parent.hash(),
            number: p.number,
            timestamp: p.timestamp,
            gas_limit: p.gas_limit,
            gas_used: p.gas_used,
            base_fee: p.base_fee_per_gas,
        }
    }
}

/// `header_form`: the rules a Profile-1 header breaks on its own. B1 (the
/// extra layout), B3 (difficulty, nonce, mixHash and ommersHash zero), B8
/// (requestsHash present), B9 (blob gas fields zero), B10 (slotNumber =
/// number) and A23 (gasLimit). The 24-element layout itself (B5, B6, B11,
/// B12) is the decoder's ([`Profile1Header::decode`]).
pub fn check_profile1_header_form(
    header: &Profile1Header,
    gas_limit: u64,
) -> Result<(), Profile1HeaderInvalid> {
    let h = &header.header;
    // B1: one extra layout.
    header.extra().map_err(Profile1HeaderInvalid::Extra)?;
    // B3: constant fields.
    if h.difficulty != U256::ZERO {
        return Err(Profile1HeaderInvalid::Difficulty(h.difficulty));
    }
    if !h.nonce.is_zero() {
        return Err(Profile1HeaderInvalid::Nonce);
    }
    if h.mix_hash != B256::ZERO {
        return Err(Profile1HeaderInvalid::MixHash(h.mix_hash));
    }
    if h.ommers_hash != B256::ZERO {
        return Err(Profile1HeaderInvalid::OmmersHash(h.ommers_hash));
    }
    // B8: present. Its value is a deferred field (AM25: N−1's EIP-7685
    // requests hash), compared with this node's execution of the parent
    // (the deferred check and the QMDB state-root job), not here.
    if h.requests_hash.is_none() {
        return Err(Profile1HeaderInvalid::RequestsHash(h.requests_hash));
    }
    // B9.
    if h.blob_gas_used != Some(0) || h.excess_blob_gas != Some(0) {
        return Err(Profile1HeaderInvalid::BlobGas {
            used: h.blob_gas_used,
            excess: h.excess_blob_gas,
        });
    }
    // B10.
    if h.slot_number != Some(h.number) {
        return Err(Profile1HeaderInvalid::SlotNumber {
            slot: h.slot_number,
            number: h.number,
        });
    }
    // A23.
    if h.gas_limit != gas_limit {
        return Err(Profile1HeaderInvalid::GasLimit {
            got: h.gas_limit,
            want: gas_limit,
        });
    }
    Ok(())
}

/// `header_link`: against the parent, parentHash and number = parent + 1, B4
/// (import half: on the slot grid, a later slot than the parent's) and B14
/// (the EIP-1559 base fee from the parent header as written).
pub fn check_profile1_header_link(
    header: &Profile1Header,
    parent: &Profile1ParentLink,
    grid: Profile1SlotGrid,
) -> Result<(), Profile1HeaderInvalid> {
    let h = &header.header;
    if h.parent_hash != parent.hash || Some(h.number) != parent.number.checked_add(1) {
        return Err(Profile1HeaderInvalid::Parent(format!(
            "block {} names parent {}, given parent is block {} {}",
            h.number, h.parent_hash, parent.number, parent.hash
        )));
    }
    // B4 (import half, AM27): not before the parent, on the slot grid, and
    // in a later slot than the parent's (`time >= parent.time + I`).
    check_profile1_import_time(h.timestamp, parent.timestamp, grid)?;
    // B14: from the parent header as written.
    let want = parent
        .base_fee
        .map(|base_fee| {
            alloy_eips::eip1559::calc_next_block_base_fee(
                parent.gas_used,
                parent.gas_limit,
                base_fee,
                BaseFeeParams::ethereum(),
            )
        })
        .ok_or_else(|| Profile1HeaderInvalid::Parent("parent has no base fee".to_owned()))?;
    if h.base_fee_per_gas != Some(want) {
        return Err(Profile1HeaderInvalid::BaseFee {
            got: h.base_fee_per_gas,
            want,
        });
    }
    Ok(())
}

/// B13: gasUsed (the parent's, carried at depth 1) within the parent's
/// gasLimit; the draft lists it under `deferred_fields`.
pub fn check_profile1_gas_used(
    header: &Profile1Header,
    parent: &Profile1ParentLink,
) -> Result<(), Profile1HeaderInvalid> {
    if header.header.gas_used > parent.gas_limit {
        return Err(Profile1HeaderInvalid::GasUsed {
            used: header.header.gas_used,
            limit: parent.gas_limit,
        });
    }
    Ok(())
}

impl Profile1HeaderInvalid {
    /// The includability check id of this refusal (the draft's stage H):
    /// `header_form`, `header_link` or `deferred_fields` (B13). `None` for
    /// the rules the draft argues outside the check (the seal, the proposer,
    /// the QC, the view and the live clock bound).
    pub const fn check_id(&self) -> Option<crate::deferred_check::CheckId> {
        use crate::deferred_check::CheckId;
        match self {
            Self::Extra(_)
            | Self::Difficulty(_)
            | Self::Nonce
            | Self::MixHash(_)
            | Self::OmmersHash(_)
            | Self::RequestsHash(_)
            | Self::BlobGas { .. }
            | Self::SlotNumber { .. }
            | Self::GasLimit { .. } => Some(CheckId::HeaderForm),
            Self::Parent(_)
            | Self::TimeBeforeParent { .. }
            | Self::TimeOffGrid { .. }
            | Self::TimeSameSlot { .. }
            | Self::BaseFee { .. } => Some(CheckId::HeaderLink),
            Self::GasUsed { .. } => Some(CheckId::DeferredFields),
            Self::Qc(_)
            | Self::Seal(_)
            | Self::Proposer { .. }
            | Self::TimeFuture { .. }
            | Self::HeaderViewBound { .. }
            | Self::HeaderLeader { .. } => None,
        }
    }
}

/// The import-time checks of a Profile-1 header against its parent.
/// `is_ancestor(hash)` answers whether `hash` is the parent or one of its
/// ancestors (B1: the embedded QC names an ancestor of the block).
///
/// The includability draft's stage H runs the same pieces:
/// [`check_profile1_header_link`] (`header_link`),
/// [`check_profile1_header_form`] (`header_form`) and
/// [`check_profile1_gas_used`] (B13, `deferred_fields`).
pub fn validate_profile1_header(
    header: &Profile1Header,
    parent: &Profile1Header,
    rules: &Profile1HeaderRules<'_>,
    is_ancestor: impl Fn(B256) -> bool,
) -> Result<Profile1HeaderView, Profile1HeaderInvalid> {
    let parent_view = profile1_header_view(parent)?;
    validate_profile1_header_on_link(
        header,
        &Profile1ParentLink::of(parent),
        parent_view,
        rules,
        is_ancestor,
    )
}

/// [`validate_profile1_header`] against the parent's link fields and view
/// instead of its full header: for a caller that holds the parent under its
/// authenticated hash but not its 24-element encoding (reth's stored header
/// lacks `mobileRegistryRoot`).
pub fn validate_profile1_header_on_link(
    header: &Profile1Header,
    link: &Profile1ParentLink,
    parent_view: u64,
    rules: &Profile1HeaderRules<'_>,
    is_ancestor: impl Fn(B256) -> bool,
) -> Result<Profile1HeaderView, Profile1HeaderInvalid> {
    let h = &header.header;
    check_profile1_header_link(header, link, rules.grid)?;
    check_profile1_header_form(header, rules.gas_limit)?;
    check_profile1_gas_used(header, link)?;

    // B1: the view is above the parent's.
    let extra = header.extra().map_err(Profile1HeaderInvalid::Extra)?;
    if extra.view <= parent_view {
        return Err(Profile1HeaderInvalid::Parent(format!(
            "view {} is not above the parent's view {parent_view}",
            extra.view
        )));
    }

    // B3: the proposer.
    let n = u64::from(rules.validators.len());
    let leader = leader_index(extra.view, n, rules.schedule.tenure);
    let leader_address = *rules
        .validators
        .get_address(leader)
        .map_err(|error| Profile1HeaderInvalid::Qc(error.to_string()))?;
    if h.beneficiary != leader_address {
        return Err(Profile1HeaderInvalid::Proposer {
            coinbase: h.beneficiary,
            view: extra.view,
            leader: leader_address,
        });
    }

    // B1: the embedded CommitQC, zero bytes when absent.
    let qc = if extra.qc.is_empty() {
        None
    } else {
        let qc = decode_h2_qc(extra.qc)
            .map_err(|error| Profile1HeaderInvalid::Qc(format!("QC does not decode: {error}")))?;
        if qc.view == 0 || qc.block_hash == B256::ZERO {
            return Err(Profile1HeaderInvalid::Qc(
                "an absent QC is zero bytes, not an encoded empty QC".to_owned(),
            ));
        }
        if qc.view >= extra.view {
            return Err(Profile1HeaderInvalid::Qc(format!(
                "QC view {} is not below header view {}",
                qc.view, extra.view
            )));
        }
        let against = n42_consensus::void_views::speaks_against_head(qc.view, qc.block_hash);
        let verdict = if against {
            // Whatever the setting says of its view: does it stand?
            sync_anchor_verdict(&qc, rules.identity, rules.validators)
        } else {
            verify_h2_v4_sync_anchor(&qc, rules.identity, rules.validators)
        };
        match verdict {
            H2V4AnchorVerdict::Verified if against => {
                n42_consensus::void_views::stop_on_wrong_head(qc.view)
            }
            H2V4AnchorVerdict::Verified => {
                n42_consensus::void_views::note_verified_commit(qc.view, qc.block_hash);
            }
            H2V4AnchorVerdict::PrepareDomain => {
                return Err(Profile1HeaderInvalid::Qc(format!(
                    "QC for view {} is signed in the vote domain, not the commit domain",
                    qc.view
                )));
            }
            H2V4AnchorVerdict::Invalid => {
                return Err(Profile1HeaderInvalid::Qc(format!(
                    "QC for view {} is not a commit-domain quorum of the genesis set",
                    qc.view
                )));
            }
        }
        if !is_ancestor(qc.block_hash) {
            return Err(Profile1HeaderInvalid::Qc(format!(
                "QC block {} is not an ancestor",
                qc.block_hash
            )));
        }
        Some((qc.view, qc.block_hash))
    };

    // B2 (AM4): the leader's seal over sealHash, verified on import.
    let key = rules
        .validators
        .get_public_key(leader)
        .map_err(|error| Profile1HeaderInvalid::Qc(error.to_string()))?;
    header
        .verify_seal(key)
        .map_err(Profile1HeaderInvalid::Seal)?;

    Ok(Profile1HeaderView {
        view: extra.view,
        qc,
        leader_index: leader,
    })
}

/// B4, import half (AM27, AM27a): `time >= parent.time`; when `I` is a whole
/// number of seconds also `(time − G) mod I = 0` and `time >= parent.time + I`.
/// A sub-second `I` puts several slots in one second, so the header's seconds
/// cannot name a slot and only the first check applies (equal seconds pass).
/// Clock-free; checked on every import path.
pub fn check_profile1_import_time(
    time: u64,
    parent_time: u64,
    grid: Profile1SlotGrid,
) -> Result<(), Profile1HeaderInvalid> {
    if time < parent_time {
        return Err(Profile1HeaderInvalid::TimeBeforeParent {
            time,
            parent: parent_time,
        });
    }
    if !grid.interval_ms.is_multiple_of(1000) {
        return Ok(());
    }
    if !grid.is_on_grid(time) {
        return Err(Profile1HeaderInvalid::TimeOffGrid {
            time,
            genesis: grid.genesis_time,
            interval_ms: grid.interval_ms,
        });
    }
    if u128::from(time) * 1000 < u128::from(parent_time) * 1000 + u128::from(grid.interval_ms) {
        return Err(Profile1HeaderInvalid::TimeSameSlot {
            time,
            parent: parent_time,
            interval_ms: grid.interval_ms,
        });
    }
    Ok(())
}

/// B4, live half: `time <= floor(now) + 2`. Clarified 2026-11-29: every live
/// acceptance point (gossip validation, the Round-1 vote gate and live block
/// import) uses this one bound and none is stricter; historical import,
/// catch-up range import and journal replay apply no wall-clock bound.
pub fn check_profile1_vote_time(
    header: &Profile1Header,
    now_unix: u64,
) -> Result<(), Profile1HeaderInvalid> {
    let bound = n42_network::gossipsub::profile1::live_time_bound(now_unix);
    if header.header.timestamp > bound {
        return Err(Profile1HeaderInvalid::TimeFuture {
            time: header.header.timestamp,
            bound,
        });
    }
    Ok(())
}

impl Profile1HeaderInvalid {
    /// The standard's rule id, for logs and metric labels.
    pub const fn rule(&self) -> &'static str {
        match self {
            Self::Extra(_) | Self::Qc(_) => "B1",
            Self::Seal(_) => "B2",
            Self::Proposer { .. }
            | Self::Difficulty(_)
            | Self::Nonce
            | Self::MixHash(_)
            | Self::OmmersHash(_) => "B3",
            Self::TimeBeforeParent { .. }
            | Self::TimeOffGrid { .. }
            | Self::TimeSameSlot { .. }
            | Self::TimeFuture { .. } => "B4",
            Self::RequestsHash(_) => "B8",
            Self::BlobGas { .. } => "B9",
            Self::SlotNumber { .. } => "B10",
            Self::GasUsed { .. } => "B13",
            Self::BaseFee { .. } => "B14",
            Self::GasLimit { .. } => "A23",
            Self::Parent(_) => "parent",
            Self::HeaderViewBound { .. } => "AM38",
            Self::HeaderLeader { .. } => "AM38-leader",
        }
    }
}

/// Why the import gate did not admit a block.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Profile1Refusal {
    /// The header breaks a rule: permanent for this hash.
    #[error(transparent)]
    Invalid(#[from] Profile1HeaderInvalid),
    /// The header is not in the 24-element layout (B10-B12): permanent.
    #[error("profile 1 (B12): header layout: {0}")]
    Layout(String),
    /// No Profile-1 header is known for the hash: retryable.
    #[error("profile 1: no header known for block {0}")]
    HeaderUnknown(B256),
    /// The parent has not been admitted yet: retryable.
    #[error("profile 1: parent {parent} of block {hash} has not been admitted")]
    ParentUnknown { hash: B256, parent: B256 },
    /// B1 undecided: the ancestry walk to the embedded QC's block reached a
    /// header this node does not hold ({missing}) before deciding. A gap in
    /// local history is not a contradiction: retryable.
    #[error("profile 1 (B1): ancestry of block {hash} unknown below {missing}")]
    AncestryUnknown { hash: B256, missing: B256 },
    /// The void views of the chain leave no place for the header: permanent.
    #[error("profile 1: a block of view {view} is refused: void on this chain")]
    VoidView { view: u64 },
}

impl Profile1Refusal {
    /// The rule id, for logs and metric labels.
    pub const fn rule(&self) -> &'static str {
        match self {
            Self::Invalid(invalid) => invalid.rule(),
            Self::Layout(_) => "B12",
            Self::HeaderUnknown(_) => "header_unknown",
            Self::ParentUnknown { .. } => "parent_unknown",
            Self::AncestryUnknown { .. } => "ancestry_unknown",
            Self::VoidView { .. } => "void_view",
        }
    }

    /// Whether the refusal holds for the hash whatever arrives later.
    pub const fn is_permanent(&self) -> bool {
        match self {
            // AM38 item 6 judges one proposal of the block, not the block: a
            // later proposal on another justify may pass.
            Self::Invalid(
                Profile1HeaderInvalid::HeaderViewBound { .. }
                | Profile1HeaderInvalid::HeaderLeader { .. },
            ) => false,
            // B4's live bound depends on the local clock, not on the block:
            // the same block passes later, and catch-up applies no bound.
            Self::Invalid(Profile1HeaderInvalid::TimeFuture { .. }) => false,
            Self::Invalid(_) | Self::Layout(_) | Self::VoidView { .. } => true,
            _ => false,
        }
    }
}

/// Logs and counts a refusal with its rule id. `path` names the import path.
pub fn log_profile1_refusal(hash: B256, path: &'static str, refusal: &Profile1Refusal) {
    let rule = refusal.rule();
    metrics::counter!("n42_profile1_header_refused_total", "path" => path, "rule" => rule)
        .increment(1);
    tracing::warn!(
        target: "n42::profile1",
        %hash,
        path,
        rule,
        permanent = refusal.is_permanent(),
        %refusal,
        "profile 1: header refused; block not imported, not voted on"
    );
}

/// Admitted headers kept in memory. One that is no longer among them is read
/// from the store by its hash ([`Profile1ImportGate::holds`]).
const PROFILE1_GATE_CAPACITY: usize = 4096;
/// How far back the B1 ancestry walk looks for the QC's block.
pub const PROFILE1_ANCESTRY_DEPTH: usize = 256;

/// The answer of the B1 ancestry walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum B1Ancestry {
    Ancestor,
    /// A positive contradiction: the walk passed the target's height (known
    /// when its header is held) or reached genesis without meeting it.
    NotAncestor,
    /// The walk reached a header this node does not hold (named), or went
    /// deeper than the bound, before deciding.
    Undecided(B256),
}

/// B1: whether `target` is `parent_hash` or one of its ancestors, walking
/// headers from `lookup`. Refuses only on a positive contradiction: a gap in
/// local history (after a restart, the gate holds only the recent canonical
/// headers) is undecided, not a reason to refuse the block for good.
#[cfg(test)]
pub(crate) fn b1_ancestry<'a>(
    lookup: impl Fn(&B256) -> Option<&'a Profile1Header>,
    parent_hash: B256,
    target: B256,
) -> B1Ancestry {
    b1_ancestry_by(
        |hash| lookup(hash).map(|known| (known.header.number, known.header.parent_hash)),
        parent_hash,
        target,
    )
}

/// [`b1_ancestry`] over a lookup of `(number, parentHash)` by hash.
pub(crate) fn b1_ancestry_by(
    lookup: impl Fn(&B256) -> Option<(u64, B256)>,
    parent_hash: B256,
    target: B256,
) -> B1Ancestry {
    let target_number = lookup(&target).map(|(number, _)| number);
    let mut cursor = parent_hash;
    for _ in 0..PROFILE1_ANCESTRY_DEPTH {
        if cursor == target {
            return B1Ancestry::Ancestor;
        }
        let Some((number, parent)) = lookup(&cursor) else {
            return B1Ancestry::Undecided(cursor);
        };
        if target_number.is_some_and(|target_number| number <= target_number) || number == 0 {
            return B1Ancestry::NotAncestor;
        }
        cursor = parent;
    }
    B1Ancestry::Undecided(cursor)
}

/// The header of a block this node executed, from the registry. The registry
/// alone is no proof: it remembers headers merely received.
fn executed_header(hash: &B256) -> Option<Profile1Header> {
    n42_consensus::executed_fields(hash)
        .and_then(|_| n42_consensus::remembered_profile1_header(hash))
}

/// The import gate of a Profile-1 node: every block header passes
/// [`validate_profile1_header`] against its admitted parent before its
/// payload reaches execution, and the Round-1 vote passes
/// [`check_profile1_vote_time`].
#[derive(Debug)]
pub struct Profile1ImportGate {
    identity: H2V4ChainIdentity,
    validators: ValidatorSet,
    schedule: LeaderSchedule,
    gas_limit: u64,
    grid: Profile1SlotGrid,
    admitted: std::collections::HashMap<B256, Profile1Header>,
    order: std::collections::VecDeque<B256>,
    refused: std::collections::HashMap<B256, Profile1Refusal>,
    clock: Clock,
    /// Where a header that is not in `admitted` is looked for: the durable
    /// store, then the blocks executed here.
    stored: fn(&B256) -> Option<Profile1Header>,
    executed: fn(&B256) -> Option<Profile1Header>,
    /// This validator's BLS key, with which its blocks are sealed (B2);
    /// `None` on a node that does not produce.
    seal_key: Option<std::sync::Arc<n42_primitives::BlsSecretKey>>,
}

/// The gate's clock, in unix time.
#[derive(Clone, Copy, Debug)]
enum Clock {
    Millis(fn() -> u64),
    Seconds(fn() -> u64),
}

impl Clock {
    fn now_ms(self) -> u64 {
        match self {
            Self::Millis(clock) => clock(),
            Self::Seconds(clock) => clock().saturating_mul(1000),
        }
    }

    fn now_secs(self) -> u64 {
        match self {
            Self::Millis(clock) => clock() / 1000,
            Self::Seconds(clock) => clock(),
        }
    }
}

impl Profile1ImportGate {
    /// The gate of the chain `config` describes, seeded with its genesis
    /// header. The validator set is the genesis set (AM5: no staged change).
    pub fn new(
        config: &n42_chainspec::profile1::Profile1Config,
        genesis: Profile1Header,
    ) -> Result<Self, String> {
        let validators = ValidatorSet::try_new(&config.validator_infos(), config.fault_tolerance())
            .map_err(|error| error.to_string())?;
        let schedule = LeaderSchedule::resolve_profile1(config, None, None)
            .map_err(|error| error.to_string())?
            .schedule;
        let mut gate = Self {
            identity: H2V4ChainIdentity {
                chain_id: config.chain_id,
                genesis_hash: genesis.hash(),
            },
            validators,
            schedule,
            gas_limit: config.gas_limit,
            grid: Profile1SlotGrid::new(genesis.header.timestamp, config.block_interval_ms),
            admitted: Default::default(),
            order: Default::default(),
            refused: Default::default(),
            clock: Clock::Millis(crate::now_unix_ms),
            stored: n42_consensus::stored_profile1_header,
            executed: executed_header,
            seal_key: None,
        };
        gate.seed(genesis);
        Ok(gate)
    }

    /// The key this node seals its own blocks with (B2: the leader of the
    /// view signs `sealHash`).
    pub fn with_seal_key(mut self, key: std::sync::Arc<n42_primitives::BlsSecretKey>) -> Self {
        self.seal_key = Some(key);
        self
    }

    /// The key this node seals its own blocks with, when it produces.
    pub fn seal_key(&self) -> Option<std::sync::Arc<n42_primitives::BlsSecretKey>> {
        self.seal_key.clone()
    }

    /// Replaces the clock of the B4 live bound (unix seconds); for tests.
    pub fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = Clock::Seconds(clock);
        self
    }

    /// [`Self::with_clock`] in milliseconds.
    #[cfg(test)]
    pub(crate) fn with_clock_ms(mut self, clock: fn() -> u64) -> Self {
        self.clock = Clock::Millis(clock);
        self
    }

    /// The gate's clock in unix milliseconds.
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Replaces the lookups outside the gate's memory; for tests.
    #[cfg(test)]
    pub(crate) fn with_stored(mut self, stored: fn(&B256) -> Option<Profile1Header>) -> Self {
        self.stored = stored;
        self.executed = |_| None;
        self
    }

    /// Whether the gate holds `hash`, reading it back when memory has let it
    /// go. A block of this node's own is executed before any gate sees it, so
    /// its result is no proof that it was admitted.
    fn holds(&mut self, hash: B256) -> bool {
        if self.admitted.contains_key(&hash) {
            return true;
        }
        if self.refused.contains_key(&hash) {
            return false;
        }
        let Some(header) = (self.stored)(&hash)
            .or_else(|| (self.executed)(&hash).filter(|header| !self.sealed_here(header)))
            .filter(|header| header.hash() == hash)
        else {
            return false;
        };
        metrics::counter!("n42_profile1_headers_read_back_total").increment(1);
        self.remember(hash, header);
        true
    }

    /// Whether the gate refused `hash` for good.
    pub(crate) fn refuses(&self, hash: &B256) -> bool {
        self.refused.contains_key(hash)
    }

    fn sealed_here(&self, header: &Profile1Header) -> bool {
        self.seal_key
            .as_ref()
            .is_some_and(|key| header.verify_seal(&key.public_key()).is_ok())
    }

    /// The leader of `view`: it proposes and seals the blocks made for it (B3).
    pub(crate) fn leader_of(&self, view: u64) -> u32 {
        leader_index(view, u64::from(self.validators.len()), self.schedule.tenure)
    }

    /// The key of the leader of the view in `header`, if the header names that
    /// leader as its proposer (B3). The seal is not checked.
    pub(crate) fn key_of_named_leader(
        &self,
        header: &Profile1Header,
    ) -> Option<&n42_primitives::BlsPublicKey> {
        let leader = self.leader_of(profile1_header_view(header).ok()?);
        let address = self.validators.get_address(leader).ok()?;
        if *address != header.header.beneficiary {
            return None;
        }
        self.validators.get_public_key(leader).ok()
    }

    /// The slot grid the gate checks timestamps against (A17, AM27).
    pub const fn grid(&self) -> Profile1SlotGrid {
        self.grid
    }

    /// The genesis validator set: the set of every epoch on a Profile-1
    /// chain (AM5, AM40).
    pub const fn validators(&self) -> &ValidatorSet {
        &self.validators
    }

    /// The H2-v4 identity the gate checks QCs in.
    pub const fn identity(&self) -> H2V4ChainIdentity {
        self.identity
    }

    /// Trusts a header without checking it: genesis, or the durable head
    /// this node executed before a restart.
    pub fn seed(&mut self, header: Profile1Header) {
        self.remember(header.hash(), header);
    }

    /// Trusts the header encoded in `raw` as [`Self::seed`] does, for a block
    /// the execution layer persisted (reth executed it and keeps it durably):
    /// the same trust as the durable head seeded at startup. `raw` must be a
    /// 24-element header hashing to `hash`; anything else is ignored.
    /// Returns whether the gate now holds `hash`.
    pub fn seed_persisted(&mut self, hash: B256, raw: &[u8]) -> bool {
        if self.admitted.contains_key(&hash) {
            return true;
        }
        if alloy_primitives::keccak256(raw) != hash {
            return false;
        }
        let Ok(header) = Profile1Header::decode(raw) else {
            return false;
        };
        if header.hash() != hash {
            return false;
        }
        n42_consensus::remember_gov5_native_header(raw);
        self.remember(hash, header);
        true
    }

    fn remember(&mut self, hash: B256, header: Profile1Header) {
        if self.admitted.insert(hash, header).is_none() {
            self.order.push_back(hash);
        }
        while self.order.len() > PROFILE1_GATE_CAPACITY {
            match self.order.pop_front() {
                // No store has it.
                Some(genesis) if genesis == self.identity.genesis_hash => {
                    self.order.push_back(genesis);
                }
                Some(evicted) => {
                    self.admitted.remove(&evicted);
                }
                None => break,
            }
        }
    }

    /// An admitted (or seeded) header.
    pub fn header(&self, hash: &B256) -> Option<&Profile1Header> {
        self.admitted.get(hash)
    }

    /// Checks `header` against its admitted parent and admits it.
    /// Idempotent for an admitted header; a permanent refusal is remembered.
    pub fn admit(&mut self, header: Profile1Header) -> Result<B256, Profile1Refusal> {
        let hash = header.hash();
        if self.admitted.contains_key(&hash) {
            return Ok(hash);
        }
        if let Some(refusal) = self.refused.get(&hash) {
            return Err(refusal.clone());
        }
        if let Some(view) = n42_network::void_header_view(&header, hash) {
            n42_consensus::void_views::note_refused(view, &"the import of a block");
            return Err(Profile1Refusal::VoidView { view });
        }
        let parent_hash = header.header.parent_hash;
        if !self.holds(parent_hash) {
            self.admit_own_sealed(parent_hash);
        }
        let Some(parent) = self.admitted.get(&parent_hash) else {
            return Err(Profile1Refusal::ParentUnknown {
                hash,
                parent: parent_hash,
            });
        };
        let rules = Profile1HeaderRules {
            identity: self.identity,
            validators: &self.validators,
            schedule: self.schedule,
            gas_limit: self.gas_limit,
            grid: self.grid,
        };
        let admitted = &self.admitted;
        let undecided: std::cell::Cell<Option<B256>> = std::cell::Cell::new(None);
        // The walk needs links only, and a hash vouches for its header's.
        let link = |hash: &B256| {
            let of = |known: &Profile1Header| (known.header.number, known.header.parent_hash);
            admitted
                .get(hash)
                .map(of)
                .or_else(|| (self.stored)(hash).as_ref().map(of))
                .or_else(|| (self.executed)(hash).as_ref().map(of))
        };
        let is_ancestor = |target: B256| {
            match b1_ancestry_by(link, parent_hash, target) {
                B1Ancestry::Ancestor => true,
                B1Ancestry::NotAncestor => false,
                B1Ancestry::Undecided(missing) => {
                    undecided.set(Some(missing));
                    false
                }
            }
        };
        match validate_profile1_header(&header, parent, &rules, is_ancestor) {
            Ok(_) => {
                self.remember(hash, header);
                Ok(hash)
            }
            Err(Profile1HeaderInvalid::Qc(_)) if undecided.get().is_some() => {
                // Not cached: the block is kept for a later attempt once the
                // missing history is known.
                Err(Profile1Refusal::AncestryUnknown {
                    hash,
                    missing: undecided.get().unwrap_or_default(),
                })
            }
            Err(invalid) => {
                let refusal = Profile1Refusal::Invalid(invalid);
                self.refuse(hash, refusal.clone());
                Err(refusal)
            }
        }
    }

    /// Decodes the exact header encoding behind `hash` and admits it.
    pub fn admit_raw(&mut self, hash: B256, raw: &[u8]) -> Result<B256, Profile1Refusal> {
        if alloy_primitives::keccak256(raw) != hash {
            return Err(Profile1Refusal::HeaderUnknown(hash));
        }
        if self.admitted.contains_key(&hash) {
            return Ok(hash);
        }
        let header = match Profile1Header::decode(raw) {
            Ok(header) => header,
            Err(error) => {
                let refusal = Profile1Refusal::Layout(error.to_string());
                self.refuse(hash, refusal.clone());
                return Err(refusal);
            }
        };
        self.admit(header)
    }

    /// Admits the header of `hash` from `raw` when given, else from the
    /// encoding the network layer remembered for it, else as already
    /// admitted. A header admitted from `raw` is remembered for the
    /// execution side's payload binding.
    pub fn admit_known(&mut self, hash: B256, raw: Option<&[u8]>) -> Result<B256, Profile1Refusal> {
        match raw {
            Some(raw) => {
                let admitted = self.admit_raw(hash, raw)?;
                n42_consensus::remember_gov5_native_header(raw);
                Ok(admitted)
            }
            None => match n42_consensus::gov5_native_header_rlp(&hash) {
                Some(raw) => self.admit_raw(hash, &raw),
                None => self
                    .header(&hash)
                    .map(|_| hash)
                    .ok_or(Profile1Refusal::HeaderUnknown(hash)),
            },
        }
    }

    /// A block this validator sealed itself never arrives over an import
    /// path, so its children would find no parent. Its header is taken from
    /// the native-header registry only when the seal verifies under this
    /// gate's own key, and is then admitted under the same rules as any other.
    pub fn admit_own_sealed(&mut self, hash: B256) -> bool {
        match self.own_sealed(&hash) {
            Some(header) => self.admit(header).is_ok(),
            None => self.admitted.contains_key(&hash),
        }
    }

    /// The header of a block sealed under this gate's own key that the gate
    /// has not admitted yet.
    pub(crate) fn own_sealed(&self, hash: &B256) -> Option<Profile1Header> {
        if self.seal_key.is_none() || self.admitted.contains_key(hash) {
            return None;
        }
        n42_consensus::remembered_profile1_header(hash).filter(|header| self.sealed_here(header))
    }

    /// Admits the header of a block decoded from the gov5 wire with
    /// [`n42_network::decode_profile1_block_rlp`].
    pub fn admit_block(
        &mut self,
        block: &n42_network::Gov5GossipBlock,
    ) -> Result<B256, Profile1Refusal> {
        let hash = block.block_hash;
        let Some(mobile_registry_root) = block.mobile_registry_root else {
            return Err(Profile1Refusal::Layout(format!(
                "block {hash} has no mobileRegistryRoot (element 24)"
            )));
        };
        let header = Profile1Header {
            header: block.header.clone(),
            mobile_registry_root,
        };
        if header.hash() != hash {
            return Err(Profile1Refusal::Layout(format!(
                "block {hash} does not carry a Profile-1 header"
            )));
        }
        self.admit(header)
    }

    fn refuse(&mut self, hash: B256, refusal: Profile1Refusal) {
        if self.refused.len() >= PROFILE1_GATE_CAPACITY {
            self.refused.clear();
        }
        self.refused.insert(hash, refusal);
    }

    /// B4, vote half, for an admitted block at the gate's clock.
    pub fn check_vote(&mut self, hash: &B256) -> Result<(), Profile1Refusal> {
        self.check_live_time(hash)
    }

    /// B4 live bound (`time <= floor(now) + 2`) for an admitted block at the
    /// gate's clock: the check of every live acceptance point. Never cached
    /// as a refusal: the header stays admitted, so the same block is accepted
    /// through catch-up (no clock) or live once the clock has moved on.
    pub fn check_live_time(&mut self, hash: &B256) -> Result<(), Profile1Refusal> {
        self.holds(*hash);
        let header = self
            .admitted
            .get(hash)
            .ok_or(Profile1Refusal::HeaderUnknown(*hash))?;
        check_profile1_vote_time(header, self.clock.now_secs()).map_err(Profile1Refusal::Invalid)
    }

    /// [`Self::admit_known`] for live block import: the clock-free checks,
    /// then the B4 live bound. Catch-up, range import and journal replay use
    /// [`Self::admit_known`] / [`Self::admit_block`] (no clock).
    pub fn admit_live_known(
        &mut self,
        hash: B256,
        raw: Option<&[u8]>,
    ) -> Result<B256, Profile1Refusal> {
        let hash = self.admit_known(hash, raw)?;
        self.check_live_time(&hash)?;
        Ok(hash)
    }

    /// [`Self::admit_block`] for live block import, with the B4 live bound.
    pub fn admit_live_block(
        &mut self,
        block: &n42_network::Gov5GossipBlock,
    ) -> Result<B256, Profile1Refusal> {
        let hash = self.admit_block(block)?;
        self.check_live_time(&hash)?;
        Ok(hash)
    }

    /// AM38 item 6 for an admitted block proposed in `proposal_view` on a
    /// justify QC of `justify_view`: the Round-1 vote needs
    /// `justify_view < header view <= proposal_view` and
    /// `leader(header view) == leader(proposal_view)`.
    pub fn check_vote_view(
        &mut self,
        hash: &B256,
        proposal_view: u64,
        justify_view: u64,
    ) -> Result<(), Profile1Refusal> {
        self.holds(*hash);
        let header = self
            .admitted
            .get(hash)
            .ok_or(Profile1Refusal::HeaderUnknown(*hash))?;
        let header_view = profile1_header_view(header)?;
        check_profile1_header_view_bound(header_view, justify_view, proposal_view)?;
        check_profile1_header_leader(
            header_view,
            proposal_view,
            u64::from(self.validators.len()),
            self.schedule.tenure,
        )?;
        Ok(())
    }
}

/// AM27 variants of V1's block 2 (parent: block 1 at `G + 8`), resealed by
/// view 2's leader: `(name, header encoding, admitted on import)`.
#[cfg(test)]
pub(crate) fn am27_block2_variants() -> Vec<(&'static str, Vec<u8>, bool)> {
    use alloy_primitives::hex;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json");
    let vector: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let decode = |value: &serde_json::Value| {
        Profile1Header::decode(&hex::decode(value.as_str().unwrap()).unwrap()).unwrap()
    };
    let block1 = decode(&vector["headers"][0]["rlp"]);
    let block2 = decode(&vector["headers"][1]["rlp"]);
    let signer = vector["headers"][1]["signerIndex"].as_u64().unwrap() as usize;
    let key: [u8; 32] = hex::decode(
        vector["validators"][signer]["blsSecretKey"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
    )
    .unwrap()
    .try_into()
    .unwrap();
    let key = n42_primitives::BlsSecretKey::from_bytes(&key).unwrap();
    let parent = block1.header.timestamp;
    assert_eq!(block2.header.timestamp, parent + 8, "V1 block 2 is parent + 8");
    [
        ("on grid, parent + 8 (V1 block 2)", parent + 8, true),
        ("skip slot, parent + 16", parent + 16, true),
        ("off grid by +1 s, parent + 9", parent + 9, false),
        ("off grid by -1 s, parent + 7", parent + 7, false),
        ("same slot, parent + 0", parent, false),
        ("before the parent, parent - 8", parent - 8, false),
    ]
    .into_iter()
    .map(|(name, time, admitted)| {
        let mut header = block2.clone();
        header.header.timestamp = time;
        header.seal(&key).unwrap();
        (name, header.encode(), admitted)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::hex;
    use n42_chainspec::profile1::profile1_chain_spec;
    use serde_json::Value;
    use std::path::Path;

    fn testdata(file: &str) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../n42-chainspec/testdata/profile1/V1")
            .join(file);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn header(value: &Value) -> Profile1Header {
        Profile1Header::decode(&hex::decode(value.as_str().unwrap()).unwrap()).unwrap()
    }

    struct Fixture {
        vector: Value,
        genesis: Profile1Header,
        block1: Profile1Header,
        block2: Profile1Header,
        validators: ValidatorSet,
        identity: H2V4ChainIdentity,
        gas_limit: u64,
        schedule: LeaderSchedule,
    }

    impl Fixture {
        fn load() -> Self {
            let vector = testdata("header_profile_v1.json");
            let (spec, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
            let validators =
                ValidatorSet::try_new(&config.validator_infos(), config.fault_tolerance()).unwrap();
            let schedule = LeaderSchedule::resolve_profile1(&config, None, None)
                .unwrap()
                .schedule;
            Self {
                block1: header(&vector["headers"][0]["rlp"]),
                block2: header(&vector["headers"][1]["rlp"]),
                vector,
                genesis,
                validators,
                identity: H2V4ChainIdentity {
                    chain_id: config.chain_id,
                    genesis_hash: spec.genesis_hash(),
                },
                gas_limit: config.gas_limit,
                schedule,
            }
        }

        fn rules(&self) -> Profile1HeaderRules<'_> {
            Profile1HeaderRules {
                identity: self.identity,
                validators: &self.validators,
                schedule: self.schedule,
                gas_limit: self.gas_limit,
                grid: Profile1SlotGrid::new(self.genesis.header.timestamp, 8000),
            }
        }

        /// Block 2's ancestors: block 1 and genesis.
        fn is_ancestor(&self) -> impl Fn(B256) -> bool + '_ {
            move |hash| hash == self.block1.hash() || hash == self.genesis.hash()
        }
    }

    fn chain_header(number: u64, parent_hash: B256) -> Profile1Header {
        Profile1Header {
            header: alloy_consensus::Header { number, parent_hash, ..Default::default() },
            mobile_registry_root: B256::ZERO,
        }
    }

    /// B1 walk: a gap in local history is undecided; only a walk that passes
    /// the QC block's height, or reaches genesis, contradicts.
    #[test]
    fn b1_ancestry_refuses_only_on_a_positive_contradiction() {
        let genesis = chain_header(0, B256::ZERO);
        let h1 = chain_header(1, genesis.hash());
        let h2 = chain_header(2, h1.hash());
        let h3 = chain_header(3, h2.hash());
        let side2 = chain_header(2, B256::repeat_byte(0xee));
        let mut held: std::collections::HashMap<B256, Profile1Header> = [&genesis, &h1, &h2, &h3, &side2]
            .into_iter()
            .map(|header| (header.hash(), header.clone()))
            .collect();
        let tip = h3.hash();
        let lookup = |held: &std::collections::HashMap<B256, Profile1Header>| {
            let held = held.clone();
            move |target: B256| b1_ancestry(|hash| held.get(hash), tip, target)
        };
        let walk = lookup(&held);
        assert_eq!(walk(h1.hash()), B1Ancestry::Ancestor);
        assert_eq!(walk(genesis.hash()), B1Ancestry::Ancestor);
        // A held block at the QC's height off this chain: contradiction.
        assert_eq!(walk(side2.hash()), B1Ancestry::NotAncestor);
        // An unknown QC block on a fully held chain: genesis reached.
        assert_eq!(walk(B256::repeat_byte(0x77)), B1Ancestry::NotAncestor);

        // After a restart the gate holds h2 and h3 only (h2 seeded, its parent
        // not): a QC naming a block below h2 is undecided, not refused.
        held.remove(&h1.hash());
        held.remove(&genesis.hash());
        let walk = lookup(&held);
        assert_eq!(walk(genesis.hash()), B1Ancestry::Undecided(h1.hash()));
        assert_eq!(walk(B256::repeat_byte(0x77)), B1Ancestry::Undecided(h1.hash()));
        assert_eq!(walk(h1.hash()), B1Ancestry::Ancestor, "the parent hash names it");
        // The held side block still contradicts: the walk passes its height.
        assert_eq!(walk(side2.hash()), B1Ancestry::NotAncestor);
    }

    #[test]
    fn v1_blocks_are_valid() {
        let f = Fixture::load();
        let rules = f.rules();
        let view1 = validate_profile1_header(&f.block1, &f.genesis, &rules, |hash| {
            hash == f.genesis.hash()
        })
        .unwrap();
        assert_eq!(view1, Profile1HeaderView { view: 1, qc: None, leader_index: 1 });
        let view2 = validate_profile1_header(&f.block2, &f.block1, &rules, f.is_ancestor()).unwrap();
        assert_eq!(view2.view, 2);
        assert_eq!(view2.leader_index, 2);
        assert_eq!(view2.qc, Some((1, f.block1.hash())));
        assert_eq!(f.vector["headers"][1]["qc"]["view"].as_u64(), Some(1));
        // Committed blocks import whatever the clock says; the vote bound
        // holds at the block's own time.
        check_profile1_vote_time(&f.block2, f.block2.header.timestamp).unwrap();
    }

    /// Every V1 refusal: the import ones by [`validate_profile1_header`] (or,
    /// for a layout the decoder cannot read, by [`Profile1Header::decode`]),
    /// the vote one by [`check_profile1_vote_time`]. The execution one (body
    /// rewards against withdrawalsRoot) is not a header check.
    #[test]
    fn every_v1_header_refusal_is_refused() {
        let f = Fixture::load();
        let rules = f.rules();
        let mut checked = 0;
        for refusal in f.vector["refusals"].as_array().unwrap() {
            let name = refusal["name"].as_str().unwrap();
            let raw = hex::decode(refusal["rlp"].as_str().unwrap()).unwrap();
            match refusal["check"].as_str().unwrap() {
                "import" => {
                    let result = Profile1Header::decode(&raw)
                        .map_err(|error| error.to_string())
                        .and_then(|header| {
                            validate_profile1_header(&header, &f.block1, &rules, f.is_ancestor())
                                .map_err(|error| error.to_string())
                        });
                    let error = result.expect_err(name);
                    eprintln!("{name}: {error}  [gov5: {}]", refusal["gov5Message"]);
                    checked += 1;
                }
                "vote" => {
                    let header = Profile1Header::decode(&raw).unwrap();
                    validate_profile1_header(&header, &f.block1, &rules, f.is_ancestor())
                        .expect("a vote-time refusal imports");
                    let now = refusal["nowUnix"].as_u64().unwrap();
                    assert_eq!(refusal["expectedError"], "ErrProfile1TimeFuture");
                    assert_eq!(
                        check_profile1_vote_time(&header, now),
                        Err(Profile1HeaderInvalid::TimeFuture {
                            time: header.header.timestamp,
                            bound: now + 2
                        }),
                        "{name}"
                    );
                    checked += 1;
                }
                "execution" => {
                    // The header is block 2 itself and valid on import.
                    let header = Profile1Header::decode(&raw).unwrap();
                    assert_eq!(header, f.block2, "{name}");
                }
                other => panic!("{name}: unknown check {other}"),
            }
        }
        // rc4 V1: 24 import refusals (AM27 adds the equal-time and off-grid
        // cases; "requestsHash absent" is static, B8) plus one vote refusal.
        assert_eq!(checked, 25);
    }

    /// B4 (AM27), import half: on the grid and in a later slot than the
    /// parent's; a skipped slot is allowed.
    #[test]
    fn am27_import_time_checks() {
        let grid = Profile1SlotGrid::new(1_000, 8_000);
        let ok = |time, parent| check_profile1_import_time(time, parent, grid);
        // On the grid, parent + 8.
        ok(1_016, 1_008).unwrap();
        // Skip slot: parent + 16.
        ok(1_024, 1_008).unwrap();
        // Off the grid by one second either way.
        assert!(matches!(ok(1_017, 1_008), Err(Profile1HeaderInvalid::TimeOffGrid { .. })));
        assert!(matches!(ok(1_015, 1_008), Err(Profile1HeaderInvalid::TimeOffGrid { .. })));
        // Same slot as the parent (parent + 0): refused.
        assert!(matches!(ok(1_008, 1_008), Err(Profile1HeaderInvalid::TimeSameSlot { .. })));
        // Before the parent; before genesis is off the grid.
        assert!(matches!(ok(1_000, 1_008), Err(Profile1HeaderInvalid::TimeBeforeParent { .. })));
        assert!(matches!(ok(992, 0), Err(Profile1HeaderInvalid::TimeOffGrid { .. })));
        // Block 1 on genesis: G + 8 is slot 1.
        ok(1_008, 1_000).unwrap();
        assert!(matches!(ok(1_000, 1_000), Err(Profile1HeaderInvalid::TimeSameSlot { .. })));
        // The grid is G's, not the unix epoch's: G = 1003.
        let shifted = Profile1SlotGrid::new(1_003, 8_000);
        check_profile1_import_time(1_011, 1_003, shifted).unwrap();
        assert!(check_profile1_import_time(1_016, 1_003, shifted).is_err());
        // Every refusal is a B4 refusal.
        assert_eq!(ok(1_017, 1_008).unwrap_err().rule(), "B4");
        assert_eq!(ok(1_008, 1_008).unwrap_err().rule(), "B4");
    }

    /// The slot length is the genesis's, not a constant: I = 12 s.
    #[test]
    fn am27_grid_uses_the_genesis_interval() {
        let grid = Profile1SlotGrid::new(1_000, 12_000);
        check_profile1_import_time(1_012, 1_000, grid).unwrap();
        assert!(check_profile1_import_time(1_008, 1_000, grid).is_err());
        assert!(check_profile1_import_time(1_016, 1_000, grid).is_err());
        check_profile1_import_time(1_036, 1_012, grid).unwrap();
        // A slot length that is not whole seconds (AM27a): I = 1.5 s. The
        // leader still stamps floor(slot start), but import checks only
        // `time >= parent.time`: off-grid and equal seconds both pass.
        let half = Profile1SlotGrid::new(1_000, 1_500);
        check_profile1_import_time(1_003, 1_000, half).unwrap();
        check_profile1_import_time(1_002, 1_000, half).unwrap();
        check_profile1_import_time(1_000, 1_000, half).unwrap();
        assert!(matches!(
            check_profile1_import_time(999, 1_000, half),
            Err(Profile1HeaderInvalid::TimeBeforeParent { .. })
        ));
        assert_eq!(half.plan_proposal(1_000, None, 1_000_000), (1_003, 1_003_000));
    }

    /// AM27a: a 250 ms chain stamps up to four blocks with the same second
    /// (CU1's recorded history: blocks 1 and 2 both at G + 1), and each one
    /// imports on the one before it.
    #[test]
    fn am27a_subsecond_interval_allows_equal_seconds() {
        let grid = Profile1SlotGrid::new(1_000, 250);
        check_profile1_import_time(1_001, 1_001, grid).unwrap();
        check_profile1_import_time(1_002, 1_001, grid).unwrap();
        assert_eq!(
            check_profile1_import_time(1_000, 1_001, grid).unwrap_err().rule(),
            "B4"
        );
    }

    /// A17 (AM27): the leader's stamp is the start of the first slot after
    /// the parent's that is not in the past, whatever the clock's phase.
    #[test]
    fn am27_leader_stamps_the_slot_start() {
        let g = 1_795_564_803_u64; // not a multiple of 8: the grid is G's
        let grid = Profile1SlotGrid::new(g, 8_000);
        let ms = |seconds: u64, millis: u64| u128::from(seconds) * 1000 + u128::from(millis);
        // Parent in slot 1, now early in slot 1: propose in slot 2.
        assert_eq!(grid.plan_proposal(g + 8, None, ms(g + 9, 300)), (g + 16, ms(g + 16, 0)));
        // Parent in slot 1, now late in slot 2 (a slow parent): the next
        // boundary, slot 3, not the past start of slot 2.
        assert_eq!(grid.plan_proposal(g + 8, None, ms(g + 17, 1)), (g + 24, ms(g + 24, 0)));
        // Exactly on a boundary: that slot.
        assert_eq!(grid.plan_proposal(g + 8, None, ms(g + 24, 0)), (g + 24, ms(g + 24, 0)));
        // After a timeout (24 s base timeout and a TC), the view is entered
        // mid-slot: the next boundary, still on the grid and later than the
        // parent's slot.
        let (stamp, start) = grid.plan_proposal(g + 8, None, ms(g + 8 + 24, 4_321));
        assert_eq!(stamp, g + 40);
        assert_eq!(start, ms(g + 40, 0));
        check_profile1_import_time(stamp, g + 8, grid).unwrap();
        // A scheduled stamp keeps its slot when the timer fires a few ms
        // late, and is dropped when it is in the parent's slot or long past.
        assert_eq!(grid.plan_proposal(g + 8, Some(g + 16), ms(g + 16, 7)), (g + 16, ms(g + 16, 0)));
        assert_eq!(grid.plan_proposal(g + 8, Some(g + 8), ms(g + 9, 0)), (g + 16, ms(g + 16, 0)));
        assert_eq!(grid.plan_proposal(g + 8, Some(g + 16), ms(g + 19, 0)), (g + 24, ms(g + 24, 0)));
        // An off-grid scheduled stamp (the old epoch-aligned boundary) is
        // replaced by the grid's.
        assert_eq!(grid.plan_proposal(g + 8, Some(g + 13), ms(g + 12, 0)), (g + 16, ms(g + 16, 0)));
        // Genesis is slot 0: block 1 goes in slot 1 or later.
        assert_eq!(grid.plan_proposal(g, None, ms(g, 1)), (g + 8, ms(g + 8, 0)));
        // Every planned stamp, at any clock phase, passes the import check.
        for parent in [g, g + 8, g + 80] {
            for now in (ms(g, 0)..ms(g + 120, 0)).step_by(997) {
                let (stamp, start) = grid.plan_proposal(parent, None, now);
                check_profile1_import_time(stamp, parent, grid).unwrap();
                assert!(start >= now, "never a slot in the past");
                assert!(start < now + 8_000 || stamp == parent + 8, "the first such slot");
            }
        }
    }

    /// The gate refuses AM27's off-grid and same-slot variants of V1 block 2
    /// and admits the on-grid and skip-slot ones.
    #[test]
    fn am27_gate_checks_block2_variants() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        assert_eq!(gate.grid(), Profile1SlotGrid::new(f.genesis.header.timestamp, 8000));
        gate.admit(f.block1.clone()).unwrap();
        for (name, raw, admitted) in am27_block2_variants() {
            let hash = alloy_primitives::keccak256(&raw);
            let result = gate.admit_raw(hash, &raw);
            if admitted {
                assert_eq!(result, Ok(hash), "{name}");
            } else {
                let refusal = result.expect_err(name);
                assert_eq!(refusal.rule(), "B4", "{name}: {refusal}");
                assert!(refusal.is_permanent(), "{name}");
            }
        }
    }

    thread_local! {
        static TEST_NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn test_now() -> u64 {
        TEST_NOW.with(std::cell::Cell::get)
    }

    fn set_test_now(now: u64) {
        TEST_NOW.with(|cell| cell.set(now));
    }

    /// B4 (clarified 2026-11-29): the live bound is `time <= floor(now) + 2`.
    #[test]
    fn b4_live_bound_is_floor_now_plus_two() {
        let f = Fixture::load();
        let time = f.block2.header.timestamp;
        for (now, ok) in [
            (time, true),
            (time - 1, true),
            (time - 2, true),
            (time - 3, false),
        ] {
            let result = check_profile1_vote_time(&f.block2, now);
            assert_eq!(result.is_ok(), ok, "now = time - {}", time - now);
            if let Err(error) = result {
                assert_eq!(
                    error,
                    Profile1HeaderInvalid::TimeFuture {
                        time,
                        bound: now + 2
                    }
                );
            }
        }
    }

    /// Live import and the Round-1 vote refuse `floor(now) + 3` and accept
    /// `floor(now) + 2` and `+ 1`; the refusal is not cached, so the same
    /// block passes once the clock moves on.
    #[test]
    fn b4_live_import_and_vote_share_the_bound() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone())
            .unwrap()
            .with_clock(test_now);
        let time = f.block2.header.timestamp;
        set_test_now(time - 3);
        gate.admit_live_known(f.block1.hash(), Some(&f.block1.encode()))
            .unwrap();
        let raw = f.block2.encode();
        let hash = f.block2.hash();

        let refusal = gate.admit_live_known(hash, Some(&raw)).unwrap_err();
        assert_eq!(refusal.rule(), "B4", "{refusal}");
        assert!(matches!(
            refusal,
            Profile1Refusal::Invalid(Profile1HeaderInvalid::TimeFuture { .. })
        ));
        assert!(
            !refusal.is_permanent(),
            "clock-dependent, not the block's fault"
        );
        assert_eq!(gate.check_vote(&hash), Err(refusal));

        for ahead in [2, 1, 0] {
            set_test_now(time - ahead);
            assert_eq!(
                gate.admit_live_known(hash, Some(&raw)),
                Ok(hash),
                "+{ahead}"
            );
            assert_eq!(gate.check_vote(&hash), Ok(()), "+{ahead}");
        }
    }

    /// Catch-up, range import and journal replay admit through the
    /// clock-free gate: a header far ahead of the injected clock is accepted
    /// there, while live import of the same header is refused (B4).
    #[test]
    fn b4_catchup_admits_without_a_clock() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        set_test_now(0);
        let mut live = Profile1ImportGate::new(&config, f.genesis.clone())
            .unwrap()
            .with_clock(test_now);
        live.admit(f.block1.clone()).unwrap();
        let raw = f.block2.encode();
        let hash = f.block2.hash();
        assert!(matches!(
            live.admit_live_known(hash, Some(&raw)),
            Err(Profile1Refusal::Invalid(
                Profile1HeaderInvalid::TimeFuture { .. }
            ))
        ));
        // A live refusal does not poison catch-up of the same block.
        assert_eq!(live.admit_raw(hash, &raw), Ok(hash));

        let mut catchup = Profile1ImportGate::new(&config, f.genesis.clone())
            .unwrap()
            .with_clock(test_now);
        assert_eq!(catchup.admit(f.block1.clone()), Ok(f.block1.hash()));
        assert_eq!(catchup.admit_raw(hash, &raw), Ok(hash));
        assert_eq!(catchup.admit(f.block2.clone()), Ok(hash));
    }

    /// AM38 item 6: `justify.view < header.view <= proposal.view`, at the
    /// Round-1 vote. A block re-proposed in a later view with its old header
    /// is voted; a header at or below the justify view, or above the
    /// proposal view, is refused.
    #[test]
    fn am38_header_view_bound_at_the_vote() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        gate.admit(f.block1.clone()).unwrap();
        let hash = gate.admit(f.block2.clone()).unwrap();
        let h = profile1_header_view(&f.block2).unwrap();
        let parent = profile1_header_view(&f.block1).unwrap();
        assert!(parent < h);

        // Proposed in its own view on the parent's QC.
        assert_eq!(gate.check_vote_view(&hash, h, parent), Ok(()));
        // Re-proposed by the same leader four views later (n = 4, tenure 1),
        // old header kept, same justify.
        assert_eq!(gate.check_vote_view(&hash, h + 4, parent), Ok(()));
        // header.view <= justify.view.
        for justify in [h, h + 1] {
            let refusal = gate.check_vote_view(&hash, h + 4, justify).unwrap_err();
            assert_eq!(refusal.rule(), "AM38", "{refusal}");
            assert!(matches!(
                refusal,
                Profile1Refusal::Invalid(Profile1HeaderInvalid::HeaderViewBound { .. })
            ));
        }
        // header.view > proposal.view.
        let refusal = gate.check_vote_view(&hash, h - 1, parent).unwrap_err();
        assert_eq!(refusal.rule(), "AM38", "{refusal}");
        assert!(
            !refusal.is_permanent(),
            "judges the proposal, not the block"
        );
        // Unknown header: no vote.
        assert_eq!(
            gate.check_vote_view(&B256::repeat_byte(0x99), h, parent),
            Err(Profile1Refusal::HeaderUnknown(B256::repeat_byte(0x99)))
        );

        assert_eq!(check_profile1_header_view_bound(5, 4, 5), Ok(()));
        assert_eq!(check_profile1_header_view_bound(5, 4, 9), Ok(()));
        assert!(check_profile1_header_view_bound(4, 4, 9).is_err());
        assert!(check_profile1_header_view_bound(6, 4, 5).is_err());
    }

    /// AM38 item 6 leader match at the Round-1 vote: the block in a proposal
    /// was sealed by the proposal's own leader.
    #[test]
    fn am38_header_leader_matches_the_proposal_leader() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        gate.admit(f.block1.clone()).unwrap();
        let hash = gate.admit(f.block2.clone()).unwrap();
        let h = profile1_header_view(&f.block2).unwrap();
        let parent = profile1_header_view(&f.block1).unwrap();
        assert_eq!(gate.schedule.tenure, 1);
        assert_eq!(gate.validators.len(), 4);

        // header.view == proposal.view: its own leader.
        assert_eq!(gate.check_vote_view(&hash, h, parent), Ok(()));
        // Another leader's block (tenure 1: view h + 1 is led by the next
        // validator), inside the header-view range: refused.
        for proposal_view in [h + 1, h + 2, h + 3] {
            let refusal = gate
                .check_vote_view(&hash, proposal_view, parent)
                .unwrap_err();
            assert_eq!(refusal.rule(), "AM38-leader", "{refusal}");
            assert!(matches!(
                refusal,
                Profile1Refusal::Invalid(Profile1HeaderInvalid::HeaderLeader {
                    header_leader: 2,
                    ..
                })
            ));
            assert!(
                !refusal.is_permanent(),
                "judges the proposal, not the block"
            );
        }

        // leaderTenure 4: one leader holds views 0-3, the next 4-7. The
        // block was admitted under the genesis schedule; the vote rule then
        // reads the gate's tenure.
        gate.schedule.tenure = 4;
        assert!(h < 4 && parent < h);
        // Re-proposed by the same leader later in its tenure.
        assert_eq!(gate.check_vote_view(&hash, 3, parent), Ok(()));
        assert_eq!(gate.check_vote_view(&hash, h, parent), Ok(()));
        // The next tenure's leader carrying it: refused.
        let refusal = gate.check_vote_view(&hash, 4, parent).unwrap_err();
        assert_eq!(refusal.rule(), "AM38-leader", "{refusal}");

        // The pure rule.
        assert_eq!(check_profile1_header_leader(5, 5, 4, 1), Ok(()));
        assert!(check_profile1_header_leader(5, 6, 4, 1).is_err());
        assert_eq!(check_profile1_header_leader(8, 11, 4, 4), Ok(()));
        assert_eq!(check_profile1_header_leader(9, 9, 4, 4), Ok(()));
        assert!(check_profile1_header_leader(11, 12, 4, 4).is_err());
        assert!(check_profile1_header_leader(3, 4, 4, 4).is_err());
    }

    /// The import refuses a block of a void view and one with a void QC, for good. A CommitQC
    /// of the start head with another view than the setting says stops the node, when it
    /// verifies, and only then.
    #[test]
    fn the_import_holds_a_block_against_the_void_views() {
        use n42_consensus::void_views::{TEST_RANGE, set};
        use n42_chainspec::profile1::profile1_extra;
        use n42_network::h2_wire::{H2QuorumCertificate, encode_h2_qc};
        use n42_primitives::bls::AggregateSignature;
        set(TEST_RANGE).unwrap();
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let keys: Vec<_> = (0..4)
            .map(|index| {
                let text = f.vector["validators"][index]["blsSecretKey"].as_str().unwrap();
                let bytes = hex::decode(text.trim_start_matches("0x")).unwrap();
                n42_primitives::BlsSecretKey::from_bytes(&bytes.try_into().unwrap()).unwrap()
            })
            .collect();
        let commit = |view: u64, block_hash: B256, signed: B256| {
            let message = n42_primitives::consensus::h2_v4_commit_signing_message(
                f.identity, view, signed, B256::ZERO,
            );
            let signatures: Vec<_> = keys[..3].iter().map(|key| key.sign_h2_v4(&message)).collect();
            let aggregate =
                AggregateSignature::aggregate(&signatures.iter().collect::<Vec<_>>()).unwrap();
            H2QuorumCertificate {
                view,
                block_hash,
                aggregate_signature: aggregate.to_bytes().to_vec(),
                signers_bitmap: vec![4, 0, 0b0111],
            }
        };
        let block = |view: u64, qc: Option<H2QuorumCertificate>| {
            let mut header = f.block2.clone();
            let leader = leader_index(view, 4, f.schedule.tenure);
            header.header.beneficiary = *f.validators.get_address(leader).unwrap();
            let qc = qc.map(|qc| encode_h2_qc(&qc).unwrap()).unwrap_or_default();
            header.header.extra_data = profile1_extra(view, &qc);
            header.seal(&keys[leader as usize]).unwrap();
            header
        };
        let gate = || {
            let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
            gate.admit(f.block1.clone()).unwrap();
            gate
        };
        let (l, last) = (TEST_RANGE.after, TEST_RANGE.through);
        let void = |header: Profile1Header| {
            let refusal = gate().admit(header).unwrap_err();
            assert!(refusal.is_permanent(), "{refusal}");
            matches!(refusal, Profile1Refusal::VoidView { .. })
        };
        assert!(void(block(l + 1, None)) && void(block(last, None)));
        let other = f.block1.hash();
        assert!(void(block(last + 2, Some(commit(last, other, other)))));
        assert!(gate().admit(block(l, None)).is_ok());
        assert!(gate().admit(block(last + 1, None)).is_ok());

        // The start head's CommitQC. A forged one is refused like any forged one.
        let head = TEST_RANGE.hash;
        assert!(!void(block(last + 2, Some(commit(l + 3, head, other)))));
        for view in [l - 1, l + 3] {
            let wrong = block(last + 2, Some(commit(view, head, head)));
            let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                gate().admit(wrong)
            }));
            let line = *stopped.unwrap_err().downcast::<String>().unwrap();
            assert!(line.contains(&format!("is of view {view}")), "{line}");
        }
        // Once the right one was seen, another one says nothing against the setting.
        let _ = gate().admit(block(last + 2, Some(commit(l, head, head))));
        assert!(void(block(last + 2, Some(commit(l + 3, head, head)))));
    }

    /// A leader's own block reaches its gate through no import path. Its
    /// child still finds the parent: the remembered header is admitted when
    /// its seal verifies under the gate's own key, and only then.
    #[test]
    fn own_sealed_parent_is_admitted_only_under_the_own_key() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let key = |index: usize| {
            let hex_key = f.vector["validators"][index]["blsSecretKey"].as_str().unwrap();
            let bytes: [u8; 32] = hex::decode(hex_key.trim_start_matches("0x"))
                .unwrap()
                .try_into()
                .unwrap();
            std::sync::Arc::new(n42_primitives::BlsSecretKey::from_bytes(&bytes).unwrap())
        };
        n42_consensus::remember_gov5_native_header(&f.block1.encode());

        let mut no_key = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        assert!(matches!(
            no_key.admit(f.block2.clone()),
            Err(Profile1Refusal::ParentUnknown { .. })
        ));
        // Validator 0 did not seal block 1 (view 1's leader is validator 1).
        let mut other = Profile1ImportGate::new(&config, f.genesis.clone())
            .unwrap()
            .with_seal_key(key(0));
        assert!(matches!(
            other.admit(f.block2.clone()),
            Err(Profile1Refusal::ParentUnknown { .. })
        ));
        let mut sealer = Profile1ImportGate::new(&config, f.genesis.clone())
            .unwrap()
            .with_seal_key(key(1));
        assert_eq!(sealer.admit(f.block2.clone()).unwrap(), f.block2.hash());
        assert!(sealer.header(&f.block1.hash()).is_some());
    }

    /// Memory is a cache: a parent it has let go is read back from the store
    /// by hash, a header that is not the one asked for is no parent, and
    /// genesis, which no store has, stays.
    #[test]
    fn a_parent_let_go_by_memory_is_read_back_by_its_hash() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        fn stored(hash: &B256) -> Option<Profile1Header> {
            let f = Fixture::load();
            [f.block1, f.block2].into_iter().find(|header| header.hash() == *hash)
        }
        fn another(_: &B256) -> Option<Profile1Header> {
            Some(Fixture::load().block2)
        }
        let flooded = |executed: fn(&B256) -> Option<Profile1Header>| {
            let mut gate = Profile1ImportGate::new(&config, f.genesis.clone())
                .unwrap()
                .with_stored(executed);
            gate.admit(f.block1.clone()).unwrap();
            for number in 0..PROFILE1_GATE_CAPACITY as u64 + 10 {
                let mut sibling = f.block1.clone();
                sibling.header.gas_used = 1_000_000 + number;
                gate.seed(sibling);
            }
            assert!(gate.header(&f.block1.hash()).is_none(), "let go");
            assert!(gate.header(&f.genesis.hash()).is_some(), "genesis stays");
            assert_eq!(gate.admitted.len(), PROFILE1_GATE_CAPACITY);
            assert_eq!(gate.order.len(), PROFILE1_GATE_CAPACITY);
            gate
        };
        assert_eq!(flooded(stored).admit(f.block2.clone()).unwrap(), f.block2.hash());
        for lookup in [another as fn(&B256) -> Option<Profile1Header>, |_| None] {
            assert!(matches!(
                flooded(lookup).admit(f.block2.clone()),
                Err(Profile1Refusal::ParentUnknown { .. })
            ));
        }
        // The vote checks read it back too.
        assert!(!matches!(
            flooded(stored).check_vote(&f.block1.hash()),
            Err(Profile1Refusal::HeaderUnknown(_))
        ));
        assert!(!matches!(
            flooded(stored).check_vote_view(&f.block1.hash(), 1, 0),
            Err(Profile1Refusal::HeaderUnknown(_))
        ));
    }

    /// A leader's own block is executed before any gate sees it. If the gate
    /// refuses it, its result makes it neither a block to vote on nor a parent;
    /// a gate that did not seal it takes a filed result as the proof it is.
    #[test]
    fn an_own_block_the_gate_refuses_is_not_read_back() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let hex_key = f.vector["validators"][1]["blsSecretKey"].as_str().unwrap();
        let bytes: [u8; 32] = hex::decode(hex_key.trim_start_matches("0x"))
            .unwrap()
            .try_into()
            .unwrap();
        let key = std::sync::Arc::new(n42_primitives::BlsSecretKey::from_bytes(&bytes).unwrap());
        let mut wrong = f.block1.clone();
        wrong.header.timestamp += 1;
        wrong.seal(&key).unwrap();
        let hash = wrong.hash();
        n42_consensus::remember_gov5_native_header(&wrong.encode());
        let gate = || Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        assert!(!gate().holds(hash), "a header merely received");
        let fields = n42_consensus::ExecutedFields::carried_by(&wrong.header);
        n42_consensus::remember_executed_fields(hash, fields).unwrap();
        assert!(gate().holds(hash), "executed here, sealed by another");

        let mut sealer = gate().with_seal_key(key);
        let mut child = f.block2.clone();
        child.header.parent_hash = hash;
        assert!(matches!(
            sealer.admit(child),
            Err(Profile1Refusal::ParentUnknown { .. })
        ));
        for _ in 0..2 {
            assert!(!sealer.admit_own_sealed(hash));
            assert!(matches!(
                sealer.check_vote(&hash),
                Err(Profile1Refusal::HeaderUnknown(_))
            ));
        }
    }

    /// The lookup as a node runs it: from the installed store.
    #[test]
    fn a_header_of_the_installed_store_is_held() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut header = f.block1.clone();
        header.header.gas_used = 123_457;
        let dir = tempfile::tempdir().unwrap();
        let (store, _) =
            crate::native_header_store::NativeHeaderStore::open(dir.path().join("h.store"))
                .unwrap();
        store.append(1, &header.encode()).unwrap();
        assert!(
            n42_consensus::install_native_header_backend(std::sync::Arc::new(store)),
            "no other test of this binary installs one"
        );
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        assert!(gate.holds(header.hash()));
        assert!(!gate.holds(f.block2.hash()));
    }

    /// B6 / A8: block N's withdrawalsRoot is the rewards root of
    /// `devBlockReward` to its coinbase and to the faucet.
    #[test]
    fn v1_withdrawals_roots_are_the_dev_rewards() {
        let f = Fixture::load();
        let faucet: Address = "0x42e9819036f61bF665D5f727E8C03121f12f586e".parse().unwrap();
        let reward = U256::from(1_000_000_000_000_000_000_u64);
        for block in [&f.block1, &f.block2] {
            let rewards = [
                n42_consensus::Gov5Reward { address: block.header.beneficiary, amount: reward },
                n42_consensus::Gov5Reward { address: faucet, amount: reward },
            ];
            assert_eq!(
                Some(n42_consensus::gov5_native_rewards_root(&rewards)),
                block.header.withdrawals_root
            );
        }
    }

    /// Bytes given for an admitted hash are still compared with it.
    #[test]
    fn other_bytes_for_an_admitted_hash_are_refused() {
        let f = Fixture::load();
        let (_, config, _) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut gate = Profile1ImportGate::new(&config, f.genesis.clone()).unwrap();
        let hash = f.genesis.hash();
        assert_eq!(gate.admit_known(hash, Some(&f.genesis.encode())), Ok(hash));
        let refused = gate.admit_known(hash, Some(b"junk"));
        assert_eq!(refused, Err(Profile1Refusal::HeaderUnknown(hash)));
    }
}
