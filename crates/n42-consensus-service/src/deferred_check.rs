//! Includability under deferred execution (Profile 1, A13): the pre-vote
//! check of a proposed block against the parent's post-state, the rule that
//! keeps execution from ever failing a block that gathered a PrepareQC.
//!
//! The rule is n42-rs `docs/P1_INCLUDABILITY_DRAFT.md` (rule content final,
//! n42-90 2026-12-01; vectors `n42-p1-includability-vectors-1`, copied to
//! `testdata/p1_includability/`). Every refusal carries the draft's check id
//! ([`CheckId`]); a block failing several conditions reports the first in
//! the draft's total order (section 3.3):
//!
//! - stage 0, the envelope, by transaction index: `tx_decode`, `tx_type`,
//!   `chain_id`, `signature`;
//! - stage 1, the transaction alone, by index: `priority_fee_above_fee_cap`,
//!   `fee_cap_below_base_fee`, `empty_authorization_list`, `initcode_size`,
//!   `nonce_max`, `intrinsic_gas`, `floor_gas`, `execution_gas_cap`;
//! - stage 2, the block: `block_gas` (the sum of gas limits);
//! - stage 3, the block: `authority_is_sender` (any recovered EIP-7702
//!   authority that is also a sender of the block, either order, the
//!   transaction's own sender included);
//! - stage 4, the parent state by index: `sender_code`, `nonce`;
//! - stage 5, the parent state per sender: `balance`, from the parent
//!   balance alone (no credit from the block).
//!
//! [`deferred_tx_plan`] runs stages 0 to 3, [`check_sender_states`] stages
//! 4 and 5, and [`IncludabilityFilter`] applies the same rule to the block a
//! leader builds. EIP-7702 authorities are recovered (one ecrecover each)
//! only when stage 3 reads them ([`Authorities`]): every cheaper stateless
//! stage runs first, so a block refused by stages 0 to 2 costs no authority
//! recovery. Stage 3 is the only reader of the authorities and it follows
//! stages 0 to 2 in the draft's order, so the deferral cannot change the
//! reported id. The header/body binding ids (`tx_root`, `rewards_root`,
//! `block_size`) are checked before these, by the caller that has the
//! header (`n42-node` `el/deferred.rs`). Every sum is computed without wrapping.
//!
//! The numbers are evm2's under `SpecId::AMSTERDAM`, and under
//! `SpecId::OSAKA` for a block before `amsterdamTime`
//! ([`PlanHeader::amsterdam`]); the rule models Profile 1's fork set only.

use alloy_primitives::{Address, B256, U256};

/// gov5 `params` constants used by [`intrinsic_gas`], and the Amsterdam
/// floor prices. Each Amsterdam value is evm2's (`src/version/mod.rs`
/// AMSTERDAM table, `src/interpreter/gas.rs`).
mod gas {
    pub const TX: u64 = 21_000;
    pub const TX_CONTRACT_CREATION: u64 = 53_000;
    pub const TX_DATA_ZERO: u64 = 4;
    pub const TX_DATA_NON_ZERO_FRONTIER: u64 = 68;
    pub const TX_DATA_NON_ZERO_EIP2028: u64 = 16;
    pub const INIT_CODE_WORD: u64 = 2;
    pub const TX_ACCESS_LIST_ADDRESS: u64 = 2_400;
    pub const TX_ACCESS_LIST_STORAGE_KEY: u64 = 1_900;
    pub const PER_EMPTY_ACCOUNT: u64 = 25_000;
    pub const TX_BASE_EIP2780: u64 = 12_000;
    pub const TX_COLD_ACCOUNT_EIP2780: u64 = 3_000;
    pub const TX_VALUE_EIP2780: u64 = 6_000;
    pub const TX_AUTH_BASE_EIP2780: u64 = 7_816;
    pub const CREATE_ACCESS_EIP8038: u64 = 12_000;
    pub const TX_ACCESS_LIST_ADDRESS_EIP8038: u64 = 2_900;
    pub const TX_ACCESS_LIST_STORAGE_KEY_EIP8038: u64 = 2_000;
    pub const ACCESS_LIST_BYTES_SURCHARGE_EIP7981: u64 = 64;
    pub const ACCESS_LIST_ADDRESS_BYTES: u64 = 20;
    pub const ACCESS_LIST_STORAGE_KEY_BYTES: u64 = 32;
    /// EIP-7976: 4 floor tokens per calldata byte (zero or not) at 16 gas.
    pub const FLOOR_PER_CALLDATA_BYTE_EIP7976: u64 = 64;
    /// EIP-7981: 4 floor tokens per access-list byte at 16 gas.
    pub const FLOOR_PER_ACCESS_LIST_BYTE_EIP7981: u64 = 64;
    /// EIP-7623 (before Amsterdam): 10 gas per zero calldata byte, 40 per other.
    pub const FLOOR_PER_ZERO_BYTE_EIP7623: u64 = 10;
    pub const FLOOR_PER_NON_ZERO_BYTE_EIP7623: u64 = 40;
}

/// EIP-7954 (Amsterdam): the largest top-level initcode, `2 * 0x10000`.
pub const MAX_INITCODE_SIZE: usize = 131_072;

/// EIP-3860: the largest top-level initcode before Amsterdam.
pub const MAX_INITCODE_SIZE_EIP3860: usize = 49_152;

/// EIP-8037: the regular-gas cap that binds `max(intrinsic, floor)`; before
/// Amsterdam it binds the gas limit itself (EIP-7825)
/// (evm2 `MAX_TX_GAS_LIMIT_OSAKA`, `2^24`).
pub const EXECUTION_GAS_CAP: u64 = 1 << 24;

/// The transaction types Profile 1 admits: no blob transaction (D4), no
/// 0x50 alternative-signature transaction.
pub const PROFILE1_TX_TYPES: [u8; 4] = [0, 1, 2, 4];

/// The draft's check ids (n42-rs `docs/P1_INCLUDABILITY_DRAFT.md`, round 2),
/// in its recommended order (section 3.3): stage H, the header and its
/// binding to the body, then the per-transaction stages. The outcome binds;
/// the order is informative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CheckId {
    /// The block's wire RLP `[header, transactions, verifiers, rewards]`
    /// exceeds `hotstuff.maxBlockBytes` (B15, AM2).
    BlockSize,
    /// The header import rebuilds from the payload (every field, with the
    /// body's rewards root, `slotNumber` and the admitted registry root), or
    /// the header the proposal carries, does not hash to the voted block
    /// hash.
    PayloadHeader,
    /// The header alone breaks a Profile-1 rule (B1, B3, B5/B6/B8 presence,
    /// B9-B12, A23).
    HeaderForm,
    /// The header does not link to its parent (parentHash, number, B4, B14).
    HeaderLink,
    /// The header's `parentBeaconBlockRoot` is not the parent's committee
    /// evidence root (gov5's committee-evidence link, B5).
    CommitteeEvidence,
    /// A carried field (stateRoot, receiptsRoot, logsBloom, gasUsed,
    /// requestsHash) is not this node's execution of the parent, or gasUsed
    /// exceeds the parent's gasLimit (B13).
    DeferredFields,
    /// The header's transactions root does not commit to the payload's
    /// transactions.
    TxRoot,
    /// The header's withdrawals root is not the rewards commitment of the
    /// rewards the block pays (B6).
    RewardsRoot,
    /// The body's rewards are not exactly the rewards the block pays.
    RewardsBody,
    /// A Profile-1 body whose verifier list is not empty (checked where the
    /// wire body is decoded, `n42_network::decode_profile1_block_rlp`).
    BodyVerifiers,
    /// A Profile-1 body with a fifth element, an empty one included
    /// (checked where the wire body is decoded).
    BodyZkproof,
    /// Not exactly one EIP-2718 envelope of a known type.
    TxDecode,
    /// A type other than 0, 1, 2 or 4.
    TxType,
    /// A chain id other than the chain's, or none (pre-EIP-155).
    ChainId,
    /// The sender does not recover.
    Signature,
    /// `maxPriorityFeePerGas > maxFeePerGas`.
    PriorityFeeAboveFeeCap,
    /// `maxFeePerGas < baseFeePerGas`.
    FeeCapBelowBaseFee,
    /// A type-4 transaction without authorizations.
    EmptyAuthorizationList,
    /// A creation whose initcode exceeds [`MAX_INITCODE_SIZE`].
    InitcodeSize,
    /// Nonce `2^64 - 1` (EIP-2681).
    NonceMax,
    /// `gasLimit < intrinsic`.
    IntrinsicGas,
    /// `gasLimit < floor` (EIP-7623 as EIP-7976 sets it).
    FloorGas,
    /// `max(intrinsic, floor) > 2^24` (EIP-8037).
    ExecutionGasCap,
    /// `sum(gasLimit) > header.gasLimit`.
    BlockGas,
    /// A recovered authority is also a sender of the block.
    AuthorityIsSender,
    /// The sender has code in the parent state (a delegation included).
    SenderCode,
    /// The nonce does not follow the sender's parent nonce.
    Nonce,
    /// The sender's worst case exceeds its parent balance.
    Balance,
}

impl CheckId {
    /// Whether the rule reads only the transaction and the fork's gas rules:
    /// what it refuses, no later block of the fork can carry.
    pub const fn is_gas_rule(self) -> bool {
        matches!(
            self,
            Self::InitcodeSize | Self::IntrinsicGas | Self::FloorGas | Self::ExecutionGasCap
        )
    }

    /// Every id, in evaluation order.
    pub const ORDER: [Self; 28] = [
        Self::BlockSize,
        Self::PayloadHeader,
        Self::HeaderForm,
        Self::HeaderLink,
        Self::CommitteeEvidence,
        Self::DeferredFields,
        Self::TxRoot,
        Self::RewardsRoot,
        Self::RewardsBody,
        Self::BodyVerifiers,
        Self::BodyZkproof,
        Self::TxDecode,
        Self::TxType,
        Self::ChainId,
        Self::Signature,
        Self::PriorityFeeAboveFeeCap,
        Self::FeeCapBelowBaseFee,
        Self::EmptyAuthorizationList,
        Self::InitcodeSize,
        Self::NonceMax,
        Self::IntrinsicGas,
        Self::FloorGas,
        Self::ExecutionGasCap,
        Self::BlockGas,
        Self::AuthorityIsSender,
        Self::SenderCode,
        Self::Nonce,
        Self::Balance,
    ];

    /// The draft's id.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BlockSize => "block_size",
            Self::PayloadHeader => "payload_header",
            Self::HeaderForm => "header_form",
            Self::HeaderLink => "header_link",
            Self::CommitteeEvidence => "committee_evidence",
            Self::DeferredFields => "deferred_fields",
            Self::TxRoot => "tx_root",
            Self::RewardsRoot => "rewards_root",
            Self::RewardsBody => "rewards_body",
            Self::BodyVerifiers => "body_verifiers",
            Self::BodyZkproof => "body_zkproof",
            Self::TxDecode => "tx_decode",
            Self::TxType => "tx_type",
            Self::ChainId => "chain_id",
            Self::Signature => "signature",
            Self::PriorityFeeAboveFeeCap => "priority_fee_above_fee_cap",
            Self::FeeCapBelowBaseFee => "fee_cap_below_base_fee",
            Self::EmptyAuthorizationList => "empty_authorization_list",
            Self::InitcodeSize => "initcode_size",
            Self::NonceMax => "nonce_max",
            Self::IntrinsicGas => "intrinsic_gas",
            Self::FloorGas => "floor_gas",
            Self::ExecutionGasCap => "execution_gas_cap",
            Self::BlockGas => "block_gas",
            Self::AuthorityIsSender => "authority_is_sender",
            Self::SenderCode => "sender_code",
            Self::Nonce => "nonce",
            Self::Balance => "balance",
        }
    }

    /// The id named `id`.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ORDER.into_iter().find(|check| check.as_str() == id)
    }

    /// The id a [`DeferredCheck::Refused`] reason starts with (`"<id>: ..."`),
    /// `None` for a refusal that is not one of the rule's (a carried field).
    pub fn of_reason(reason: &str) -> Option<Self> {
        Self::from_id(reason.split_once(':')?.0)
    }
}

impl std::fmt::Display for CheckId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refusal: the check id, the transaction index it was found at (`None`
/// for a block-level id), and a text for the log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{id}: {message}")]
pub struct Refusal {
    /// The check that refused.
    pub id: CheckId,
    /// The transaction index, for a per-transaction id.
    pub index: Option<usize>,
    /// What was found.
    pub message: String,
}

impl Refusal {
    /// A refusal by `id` at `index`.
    pub fn new(id: CheckId, index: Option<usize>, message: impl Into<String>) -> Self {
        Self {
            id,
            index,
            message: message.into(),
        }
    }
}

/// The fork rules intrinsic gas depends on, at the block's number and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IntrinsicRules {
    /// Homestead (contract creation price).
    pub homestead: bool,
    /// Istanbul (EIP-2028 calldata price).
    pub istanbul: bool,
    /// Shanghai (EIP-3860 init-code words).
    pub shanghai: bool,
    /// Prague (EIP-7702 authorizations).
    pub prague: bool,
    /// Amsterdam's execution set (EIP-2780, EIP-8038, EIP-7981).
    pub glamsterdam: bool,
}

impl IntrinsicRules {
    /// Every rule on: a Profile-1 chain from genesis.
    pub const ALL: Self = Self {
        homestead: true,
        istanbul: true,
        shanghai: true,
        prague: true,
        glamsterdam: true,
    };

    /// Whether these are Profile 1's: every rule on, Amsterdam's or not yet.
    pub fn profile1(self) -> bool {
        Self {
            glamsterdam: true,
            ..self
        } == Self::ALL
    }
}

/// What [`intrinsic_gas`] reads of a transaction.
#[derive(Debug, Clone, Copy)]
pub struct IntrinsicInput<'a> {
    /// Calldata or init code.
    pub data: &'a [u8],
    /// `(addresses, storage keys)` in the access list, `None` without one.
    pub access_list: Option<(u64, u64)>,
    /// Number of EIP-7702 authorizations.
    pub authorizations: u64,
    /// The transaction creates a contract.
    pub create: bool,
    /// It transfers a non-zero value.
    pub has_value: bool,
    /// Its recipient is its sender.
    pub self_transfer: bool,
}

/// gov5 `ErrGasUintOverflow`.
pub const GAS_UINT_OVERFLOW: &str = "gas uint64 overflow";

/// The EIP-2780 base, `to`-based and `value`-based charges (evm2
/// `eip2780_base_to_value_gas`): the intrinsic base and the floor's base.
fn eip2780_base(tx: &IntrinsicInput<'_>) -> u64 {
    let mut gas = gas::TX_BASE_EIP2780;
    if tx.create {
        gas += gas::CREATE_ACCESS_EIP8038;
    } else if !tx.self_transfer {
        gas += gas::TX_COLD_ACCOUNT_EIP2780;
        if tx.has_value {
            gas += gas::TX_VALUE_EIP2780;
        }
    }
    gas
}

/// gov5 `IntrinsicGas` (evm2 `intrinsic_and_floor_gas` plus
/// `eip7702_authorization_gas` under Amsterdam); `Err` when it exceeds
/// `u64`, which no gas limit covers.
pub fn intrinsic_gas(tx: IntrinsicInput<'_>, rules: IntrinsicRules) -> Result<u64, &'static str> {
    let overflow = || GAS_UINT_OVERFLOW;
    let mut gas = if rules.glamsterdam {
        eip2780_base(&tx)
    } else if tx.create && rules.homestead {
        gas::TX_CONTRACT_CREATION
    } else {
        gas::TX
    };
    let data_len = tx.data.len() as u64;
    if data_len > 0 {
        let non_zero = tx.data.iter().filter(|byte| **byte != 0).count() as u64;
        let non_zero_gas = if rules.istanbul || rules.glamsterdam {
            gas::TX_DATA_NON_ZERO_EIP2028
        } else {
            gas::TX_DATA_NON_ZERO_FRONTIER
        };
        gas = non_zero
            .checked_mul(non_zero_gas)
            .and_then(|data| gas.checked_add(data))
            .ok_or_else(overflow)?;
        gas = (data_len - non_zero)
            .checked_mul(gas::TX_DATA_ZERO)
            .and_then(|data| gas.checked_add(data))
            .ok_or_else(overflow)?;
        if tx.create && rules.shanghai {
            gas = data_len
                .div_ceil(32)
                .checked_mul(gas::INIT_CODE_WORD)
                .and_then(|words| gas.checked_add(words))
                .ok_or_else(overflow)?;
        }
    }
    if let Some((addresses, keys)) = tx.access_list {
        let (address_gas, key_gas) = if rules.glamsterdam {
            (
                gas::TX_ACCESS_LIST_ADDRESS_EIP8038
                    + gas::ACCESS_LIST_ADDRESS_BYTES * gas::ACCESS_LIST_BYTES_SURCHARGE_EIP7981,
                gas::TX_ACCESS_LIST_STORAGE_KEY_EIP8038
                    + gas::ACCESS_LIST_STORAGE_KEY_BYTES
                        * gas::ACCESS_LIST_BYTES_SURCHARGE_EIP7981,
            )
        } else {
            (gas::TX_ACCESS_LIST_ADDRESS, gas::TX_ACCESS_LIST_STORAGE_KEY)
        };
        gas = addresses
            .checked_mul(address_gas)
            .and_then(|list| gas.checked_add(list))
            .ok_or_else(overflow)?;
        gas = keys
            .checked_mul(key_gas)
            .and_then(|list| gas.checked_add(list))
            .ok_or_else(overflow)?;
    }
    if rules.prague && tx.authorizations > 0 {
        let per_auth = if rules.glamsterdam {
            gas::TX_AUTH_BASE_EIP2780
        } else {
            gas::PER_EMPTY_ACCOUNT
        };
        gas = tx
            .authorizations
            .checked_mul(per_auth)
            .and_then(|auths| gas.checked_add(auths))
            .ok_or_else(overflow)?;
    }
    Ok(gas)
}

/// The calldata floor before Amsterdam (EIP-7623): 21,000 plus 10 gas per
/// zero calldata byte and 40 per other, for a creation too.
fn floor_gas_eip7623(data: &[u8]) -> Option<u64> {
    let non_zero = data.iter().filter(|byte| **byte != 0).count() as u64;
    let zero = data.len() as u64 - non_zero;
    let zero = zero.checked_mul(gas::FLOOR_PER_ZERO_BYTE_EIP7623)?;
    non_zero
        .checked_mul(gas::FLOOR_PER_NON_ZERO_BYTE_EIP7623)?
        .checked_add(zero)?
        .checked_add(gas::TX)
}

/// The Amsterdam calldata floor (EIP-7623 as EIP-7976 and EIP-7981 set it;
/// evm2 `intrinsic_and_floor_gas` + `tx_floor_cost_with_base`): the
/// EIP-2780 base plus 64 gas per calldata byte and per access-list byte.
/// No initcode words, no authorizations. `None` when it exceeds `u64`.
pub fn floor_gas(tx: IntrinsicInput<'_>) -> Option<u64> {
    let (addresses, keys) = tx.access_list.unwrap_or_default();
    let list_bytes = addresses
        .checked_mul(gas::ACCESS_LIST_ADDRESS_BYTES)?
        .checked_add(keys.checked_mul(gas::ACCESS_LIST_STORAGE_KEY_BYTES)?)?;
    let calldata = (tx.data.len() as u64).checked_mul(gas::FLOOR_PER_CALLDATA_BYTE_EIP7976)?;
    let list = list_bytes.checked_mul(gas::FLOOR_PER_ACCESS_LIST_BYTE_EIP7981)?;
    eip2780_base(&tx).checked_add(calldata)?.checked_add(list)
}

/// One transaction as the check reads it (stage 0 decoded it).
#[derive(Debug, Clone)]
pub struct PlanTx {
    /// EIP-2718 type.
    pub tx_type: u8,
    /// Chain id; `None` for a pre-EIP-155 legacy transaction.
    pub chain_id: Option<u64>,
    /// Its sender, recovered by the caller, or why it could not be.
    pub sender: Result<Address, String>,
    /// Nonce.
    pub nonce: u64,
    /// Gas limit.
    pub gas_limit: u64,
    /// Fee cap (the gas price of a legacy or EIP-2930 transaction).
    pub max_fee_per_gas: u128,
    /// Tip cap; `None` for a legacy or EIP-2930 transaction.
    pub max_priority_fee_per_gas: Option<u128>,
    /// Recipient; `None` creates a contract.
    pub to: Option<Address>,
    /// Value.
    pub value: U256,
    /// Calldata or init code.
    pub input: alloy_primitives::Bytes,
    /// `(addresses, storage keys)` of the access list.
    pub access_list: Option<(u64, u64)>,
    /// Number of EIP-7702 authorizations.
    pub authorizations: u64,
    /// The authorities that recover ([`recover_authority`]), in tuple order;
    /// a tuple that does not recover is left out.
    pub authorities: Authorities,
}

/// The EIP-7702 authorities of a [`PlanTx`]: already recovered, or the
/// signed tuples, recovered only when stage 3 (or the builder's filter at
/// the same point) reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authorities {
    /// Recovered authorities, in tuple order.
    Recovered(Vec<Address>),
    /// Signed tuples, recovered on read ([`Self::iter`]).
    Signed(Vec<alloy_eips::eip7702::SignedAuthorization>),
}

impl Default for Authorities {
    fn default() -> Self {
        Self::Recovered(Vec::new())
    }
}

impl From<Vec<Address>> for Authorities {
    fn from(authorities: Vec<Address>) -> Self {
        Self::Recovered(authorities)
    }
}

impl Authorities {
    /// The authorities that recover, in tuple order, recovered lazily: a
    /// caller that stops early recovers no later tuple.
    pub fn iter(&self) -> impl Iterator<Item = Address> + '_ {
        let (recovered, signed): (&[Address], &[_]) = match self {
            Self::Recovered(authorities) => (authorities, &[]),
            Self::Signed(tuples) => (&[], tuples),
        };
        recovered
            .iter()
            .copied()
            .chain(signed.iter().filter_map(recover_authority))
    }
}

/// One transaction of a block: decoded, or why it does not decode.
pub type BlockTx = Result<PlanTx, String>;

/// secp256k1's group order `n`.
const SECP256K1_N: U256 = alloy_primitives::uint!(
    0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
);

/// The authority of an EIP-7702 tuple, by the coordinator's ruling (draft
/// F3): it recovers iff y-parity is 0 or 1, `0 < r < n`, `0 < s <= n/2`,
/// and secp256k1 recovery succeeds. evm2's executor applies the same bounds
/// (`ethereum/lazy_eip7702.rs` `recover_authority`).
pub fn recover_authority(auth: &alloy_eips::eip7702::SignedAuthorization) -> Option<Address> {
    #[cfg(test)]
    tests::AUTHORITY_RECOVERIES.with(|count| count.set(count.get() + 1));
    let half = SECP256K1_N >> 1;
    let (r, s) = (auth.r(), auth.s());
    if auth.y_parity() > 1 || r.is_zero() || r >= SECP256K1_N || s.is_zero() || s > half {
        return None;
    }
    auth.signature()
        .ok()?
        .recover_address_from_prehash(&auth.signature_hash())
        .ok()
}

/// The check's view of a decoded transaction with its sender (stage 0 is
/// left to [`deferred_tx_plan`]). Authorities are not recovered here: stage
/// 3 recovers them, after every cheaper stage passed ([`Authorities`]).
pub fn plan_tx(tx: &n42_tx_types::N42TxEnvelope, sender: Result<Address, String>) -> PlanTx {
    use alloy_consensus::Transaction as _;
    use alloy_eips::Typed2718 as _;
    PlanTx {
        tx_type: tx.ty(),
        chain_id: tx.chain_id(),
        sender,
        nonce: tx.nonce(),
        gas_limit: tx.gas_limit(),
        max_fee_per_gas: tx.max_fee_per_gas(),
        max_priority_fee_per_gas: tx.max_priority_fee_per_gas(),
        to: tx.kind().to().copied(),
        value: tx.value(),
        input: tx.input().clone(),
        access_list: tx.access_list().map(|list| {
            (
                list.len() as u64,
                list.iter().map(|item| item.storage_keys.len() as u64).sum(),
            )
        }),
        authorizations: tx.authorization_list().map_or(0, |list| list.len() as u64),
        authorities: tx
            .authorization_list()
            .map(|list| Authorities::Signed(list.to_vec()))
            .unwrap_or_default(),
    }
}

/// Whether a block that may hold `pq_limit` 0x05 transactions takes type `ty`.
fn type_included(ty: u8, pq_limit: u64) -> bool {
    PROFILE1_TX_TYPES.contains(&ty) || (ty == n42_tx_types::FALCON_TX_TYPE_ID && pq_limit > 0)
}

/// Whether stage 0 would refuse a decoded `tx` before its signature (its
/// type or chain id): the caller then need not recover its sender.
/// `pq_limit` is the block's [`PlanHeader::pq_limit`].
pub fn envelope_refused(tx: &n42_tx_types::N42TxEnvelope, chain_id: u64, pq_limit: u64) -> bool {
    use alloy_consensus::Transaction as _;
    use alloy_eips::Typed2718 as _;
    !type_included(tx.ty(), pq_limit) || tx.chain_id() != Some(chain_id)
}

/// What the check reads of the header.
#[derive(Debug, Clone, Copy)]
pub struct PlanHeader {
    /// Block number.
    pub number: u64,
    /// Block gas limit.
    pub gas_limit: u64,
    /// Base fee.
    pub base_fee: Option<u64>,
    /// The chain's id.
    pub chain_id: u64,
    /// How many 0x05 transactions the block may hold
    /// ([`n42_chainspec::native::pq_tx_limit`]).
    pub pq_limit: u64,
    /// Whether the block's own time is at or after `amsterdamTime` (AM51).
    pub amsterdam: bool,
}

/// One sender of the block, in first-appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderPlan {
    /// Sender.
    pub address: Address,
    /// The index of its first transaction.
    pub first_index: usize,
    /// `sum(gasLimit * maxFeePerGas + value)` over its transactions; `None`
    /// when the sum exceeds `U256` (no balance covers it).
    pub cost: Option<U256>,
}

/// The stateless result of a block: its senders and, per transaction in
/// block order, `(sender slot, nonce)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The senders in first-appearance order.
    pub senders: Vec<SenderPlan>,
    /// Per transaction: its sender's slot in `senders`, and its nonce.
    pub txs: Vec<(usize, u64)>,
}

impl Plan {
    /// Whether the block has no transaction.
    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }
}

/// Stage 0 for one decoded transaction at `index`.
fn check_envelope(header: &PlanHeader, index: usize, tx: &PlanTx) -> Result<Address, Refusal> {
    let number = header.number;
    let at = |id, message: String| Err(Refusal::new(id, Some(index), message));
    if !type_included(tx.tx_type, header.pq_limit) {
        return at(
            CheckId::TxType,
            format!("block {number} tx {index}: type {:#x} is not includable on Profile 1", tx.tx_type),
        );
    }
    match tx.chain_id {
        Some(id) if id == header.chain_id => {}
        Some(id) => {
            return at(
                CheckId::ChainId,
                format!("block {number} tx {index}: chain id {id}, want {}", header.chain_id),
            );
        }
        None => {
            return at(
                CheckId::ChainId,
                format!("block {number} tx {index}: no chain id (pre-EIP-155)"),
            );
        }
    }
    match &tx.sender {
        Ok(sender) => Ok(*sender),
        Err(error) => at(
            CheckId::Signature,
            format!("block {number} tx {index}: sender does not recover: {error}"),
        ),
    }
}

/// Stage 1 for one transaction at `index` whose sender is `from`.
fn check_alone(header: &PlanHeader, index: usize, from: Address, tx: &PlanTx) -> Result<(), Refusal> {
    let number = header.number;
    let at = |id, message: String| Err(Refusal::new(id, Some(index), message));
    let fee_cap = tx.max_fee_per_gas;
    if let Some(tip) = tx.max_priority_fee_per_gas
        && tip > fee_cap
    {
        return at(
            CheckId::PriorityFeeAboveFeeCap,
            format!("block {number} tx {index}: tip {tip} above fee cap {fee_cap}"),
        );
    }
    if let Some(base_fee) = header.base_fee
        && fee_cap < u128::from(base_fee)
    {
        return at(
            CheckId::FeeCapBelowBaseFee,
            format!("block {number} tx {index}: fee cap {fee_cap} below base fee {base_fee}"),
        );
    }
    if tx.tx_type == 4 && tx.authorizations == 0 {
        return at(
            CheckId::EmptyAuthorizationList,
            format!("block {number} tx {index}: type-4 transaction without authorizations"),
        );
    }
    let max_initcode = if header.amsterdam {
        MAX_INITCODE_SIZE
    } else {
        MAX_INITCODE_SIZE_EIP3860
    };
    if tx.to.is_none() && tx.input.len() > max_initcode {
        return at(
            CheckId::InitcodeSize,
            format!("block {number} tx {index}: initcode of {} bytes", tx.input.len()),
        );
    }
    if tx.nonce == u64::MAX {
        return at(CheckId::NonceMax, format!("block {number} tx {index}: nonce 2^64-1"));
    }
    let input = IntrinsicInput {
        data: &tx.input,
        access_list: tx.access_list,
        authorizations: tx.authorizations,
        create: tx.to.is_none(),
        has_value: !tx.value.is_zero(),
        self_transfer: tx.to == Some(from),
    };
    let intrinsic = match intrinsic_gas(
        input,
        IntrinsicRules {
            glamsterdam: header.amsterdam,
            ..IntrinsicRules::ALL
        },
    ) {
        Ok(intrinsic) if intrinsic <= tx.gas_limit => intrinsic,
        intrinsic => {
            return at(
                CheckId::IntrinsicGas,
                format!("block {number} tx {index}: intrinsic gas {intrinsic:?} exceeds gas limit {}", tx.gas_limit),
            );
        }
    };
    let floor = if header.amsterdam {
        floor_gas(input)
    } else {
        floor_gas_eip7623(input.data)
    };
    let floor = match floor {
        Some(floor) if floor <= tx.gas_limit => floor,
        floor => {
            return at(
                CheckId::FloorGas,
                format!("block {number} tx {index}: calldata floor {floor:?} exceeds gas limit {}", tx.gas_limit),
            );
        }
    };
    if !header.amsterdam && tx.gas_limit > EXECUTION_GAS_CAP {
        return at(
            CheckId::ExecutionGasCap,
            format!(
                "block {number} tx {index}: gas limit {} exceeds 2^24",
                tx.gas_limit
            ),
        );
    }
    let needed = intrinsic.max(floor);
    if needed > EXECUTION_GAS_CAP {
        return at(
            CheckId::ExecutionGasCap,
            format!("block {number} tx {index}: max(intrinsic, floor) {needed} exceeds 2^24"),
        );
    }
    Ok(())
}

/// The rewards a Profile-1 block pays (the draft's derivation, gov5's
/// `Finalize`): none when `reward` is zero; otherwise `(coinbase, reward)`,
/// followed by `(faucet, reward)` when the faucet is set and non-zero. The
/// node's builder and check derive the same list from the genesis
/// (`n42_node::sinks::Gov5WithdrawalSource`).
pub fn profile1_block_rewards(
    coinbase: Address,
    reward: U256,
    faucet: Address,
) -> Vec<n42_consensus::Gov5Reward> {
    let mut rewards = Vec::new();
    if !reward.is_zero() {
        rewards.push(n42_consensus::Gov5Reward { address: coinbase, amount: reward });
        if !faucet.is_zero() {
            rewards.push(n42_consensus::Gov5Reward { address: faucet, amount: reward });
        }
    }
    rewards
}

/// `rewards_root`, then `rewards_body`: the header's withdrawals root is the
/// rewards commitment of `paid` (B6: `keccak256` of the concatenated
/// `rlp([address, amount])`, one spelling), and the body's rewards are
/// exactly `paid`, in order.
pub fn check_rewards(
    number: u64,
    header_root: Option<B256>,
    body: &[n42_consensus::Gov5Reward],
    paid: &[n42_consensus::Gov5Reward],
) -> Result<(), Refusal> {
    let paid_root = n42_consensus::gov5_native_rewards_root(paid);
    if header_root != Some(paid_root) {
        return Err(Refusal::new(
            CheckId::RewardsRoot,
            None,
            format!(
                "block {number}: withdrawals root {header_root:?}, the rewards the block pays commit to {paid_root}"
            ),
        ));
    }
    if body != paid {
        return Err(Refusal::new(
            CheckId::RewardsBody,
            None,
            format!(
                "block {number}: the body pays {} rewards (root {}), not the block's {}",
                body.len(),
                n42_consensus::gov5_native_rewards_root(body),
                paid.len()
            ),
        ));
    }
    Ok(())
}

/// The block's stateless stages (0 to 3) in the draft's order.
pub fn deferred_tx_plan(header: PlanHeader, txs: &[BlockTx]) -> Result<Plan, Refusal> {
    let number = header.number;
    // Stage 0, by transaction index.
    let mut decoded = Vec::with_capacity(txs.len());
    let mut pq_left = header.pq_limit;
    for (index, tx) in txs.iter().enumerate() {
        let tx = tx.as_ref().map_err(|error| {
            Refusal::new(
                CheckId::TxDecode,
                Some(index),
                format!("block {number} tx {index} does not decode: {error}"),
            )
        })?;
        let sender = check_envelope(&header, index, tx)?;
        if tx.tx_type == n42_tx_types::FALCON_TX_TYPE_ID {
            pq_left = pq_left.checked_sub(1).ok_or_else(|| {
                Refusal::new(
                    CheckId::TxType,
                    Some(index),
                    format!(
                        "block {number} tx {index}: more than {} transactions of type 0x5",
                        header.pq_limit
                    ),
                )
            })?;
        }
        decoded.push((sender, tx));
    }
    // Stage 1, by transaction index.
    for (index, (from, tx)) in decoded.iter().enumerate() {
        check_alone(&header, index, *from, tx)?;
    }
    // Stage 2: the sum of gas limits (u128: no wrap).
    let block_gas: u128 = decoded.iter().map(|(_, tx)| u128::from(tx.gas_limit)).sum();
    if block_gas > u128::from(header.gas_limit) {
        return Err(Refusal::new(
            CheckId::BlockGas,
            None,
            format!("block {number}: gas limits sum to {block_gas}, above {}", header.gas_limit),
        ));
    }
    // Stage 3: no recovered authority sends in the block. The authorities
    // are recovered here, by transaction index and in tuple order, and the
    // first hit ends the stage: the same index and authority as recovering
    // them all first, with no ecrecover on a block stages 0 to 2 refused.
    let senders: std::collections::HashSet<Address> =
        decoded.iter().map(|(from, _)| *from).collect();
    for (index, (_, tx)) in decoded.iter().enumerate() {
        if let Some(authority) =
            tx.authorities.iter().find(|authority| senders.contains(authority))
        {
            return Err(Refusal::new(
                CheckId::AuthorityIsSender,
                Some(index),
                format!("block {number} tx {index}: authority {authority} is a sender of the block"),
            ));
        }
    }
    let mut plan = Plan::default();
    let mut slots: std::collections::HashMap<Address, usize> = Default::default();
    for (index, (from, tx)) in decoded.iter().enumerate() {
        let slot = *slots.entry(*from).or_insert_with(|| {
            plan.senders.push(SenderPlan {
                address: *from,
                first_index: index,
                cost: Some(U256::ZERO),
            });
            plan.senders.len() - 1
        });
        let sender = &mut plan.senders[slot];
        sender.cost = sender.cost.and_then(|cost| cost.checked_add(worst_case(tx)?));
        plan.txs.push((slot, tx.nonce));
    }
    Ok(plan)
}

/// `gasLimit * maxFeePerGas + value` (no blob gas on Profile 1); `None`
/// beyond `U256`.
fn worst_case(tx: &PlanTx) -> Option<U256> {
    U256::from(tx.gas_limit)
        .checked_mul(U256::from(tx.max_fee_per_gas))?
        .checked_add(tx.value)
}

/// What the check reads of a sender in the parent's post-state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SenderState {
    /// Nonce.
    pub nonce: u64,
    /// Balance.
    pub balance: U256,
    /// Code hash (`None` or the empty code hash: no code).
    pub code_hash: Option<B256>,
}

impl SenderState {
    /// Whether the account has code, an EIP-7702 delegation included.
    pub fn has_code(&self) -> bool {
        self.code_hash
            .is_some_and(|hash| hash != B256::ZERO && hash != EMPTY_CODE_HASH)
    }
}

/// keccak256 of empty code.
const EMPTY_CODE_HASH: B256 =
    alloy_primitives::b256!("c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470");

/// Stages 4 and 5 against the parent's post-state: `read` gives a sender's
/// state there (`None` for an account that does not exist: nonce 0,
/// balance 0, no code), once per sender. A read error is returned as
/// `Err(Ok(error))`, a refusal as `Err(Err(refusal))`.
pub fn check_sender_states<E>(
    number: u64,
    plan: &Plan,
    mut read: impl FnMut(&Address) -> Result<Option<SenderState>, E>,
) -> Result<(), Result<E, Refusal>> {
    let mut states: Vec<Option<SenderState>> = vec![None; plan.senders.len()];
    let mut next_nonce: Vec<u64> = vec![0; plan.senders.len()];
    // Stage 4, by transaction index.
    for (index, &(slot, nonce)) in plan.txs.iter().enumerate() {
        let address = plan.senders[slot].address;
        if states[slot].is_none() {
            let state = read(&address).map_err(Ok)?.unwrap_or_default();
            if state.has_code() {
                return Err(Err(Refusal::new(
                    CheckId::SenderCode,
                    Some(index),
                    format!("block {number} tx {index}: sender {address} has code"),
                )));
            }
            next_nonce[slot] = state.nonce;
            states[slot] = Some(state);
        }
        if nonce != next_nonce[slot] {
            return Err(Err(Refusal::new(
                CheckId::Nonce,
                Some(index),
                format!(
                    "block {number} tx {index}: sender {address} nonce {nonce}, expected {}",
                    next_nonce[slot]
                ),
            )));
        }
        // Stage 1 refused nonce 2^64-1, so this does not wrap.
        next_nonce[slot] = nonce + 1;
    }
    // Stage 5, per sender in first-appearance order: the parent balance
    // alone.
    for (slot, sender) in plan.senders.iter().enumerate() {
        let balance = states[slot].map(|state| state.balance).unwrap_or_default();
        if sender.cost.is_none_or(|cost| cost > balance) {
            let cost = sender
                .cost
                .map_or_else(|| "more than 2^256".to_string(), |cost| cost.to_string());
            return Err(Err(Refusal::new(
                CheckId::Balance,
                Some(sender.first_index),
                format!(
                    "block {number}: sender {} worst-case cost {cost} exceeds its parent balance {balance}",
                    sender.address
                ),
            )));
        }
    }
    Ok(())
}

/// The whole per-transaction rule (stages 0 to 5) on a block.
pub fn check_block<E>(
    header: PlanHeader,
    txs: &[BlockTx],
    read: impl FnMut(&Address) -> Result<Option<SenderState>, E>,
) -> Result<(), Result<E, Refusal>> {
    let plan = deferred_tx_plan(header, txs).map_err(Err)?;
    check_sender_states(header.number, &plan, read)
}

/// The builder's includability filter (design 3.3): the rule of
/// [`check_block`] applied one transaction at a time to the block being
/// built, so that every block this node proposes passes the check. A
/// transaction is [`IncludabilityFilter::admit`]ted (checked, nothing
/// changed) and then, once the builder has executed it,
/// [`IncludabilityFilter::commit`]ted.
#[derive(Debug)]
pub struct IncludabilityFilter {
    header: PlanHeader,
    block_gas: u64,
    included: usize,
    senders: std::collections::HashMap<Address, SenderTrack>,
    authorities: std::collections::HashSet<Address>,
}

#[derive(Debug, Clone, Copy)]
struct SenderTrack {
    next_nonce: u64,
    /// The parent balance.
    balance: U256,
    /// The worst case of the sender's committed transactions.
    cost: U256,
}

/// A transaction that passed [`IncludabilityFilter::admit`].
#[derive(Debug, Clone)]
#[must_use]
pub struct Admitted {
    sender: Address,
    gas_limit: u64,
    track: SenderTrack,
    authorities: Vec<Address>,
}

impl IncludabilityFilter {
    /// A filter for the block `header`.
    pub fn new(header: PlanHeader) -> Self {
        Self {
            header,
            block_gas: 0,
            included: 0,
            senders: Default::default(),
            authorities: Default::default(),
        }
    }

    /// Whether `tx` may follow the transactions committed so far. `read`
    /// gives a sender's state in the parent's post-state; it is called for a
    /// sender's first transaction only.
    pub fn admit<E>(
        &self,
        tx: &PlanTx,
        read: impl FnOnce(&Address) -> Result<Option<SenderState>, E>,
    ) -> Result<Admitted, Result<E, Refusal>> {
        let number = self.header.number;
        let index = self.included;
        // The candidate's index in the block, except for the block-wide
        // `block_gas`.
        let refuse = |id, message: String| {
            let at = (id != CheckId::BlockGas).then_some(index);
            Err(Err(Refusal::new(id, at, message)))
        };
        let from = check_envelope(&self.header, index, tx).map_err(Err)?;
        check_alone(&self.header, index, from, tx).map_err(Err)?;
        if u128::from(self.block_gas) + u128::from(tx.gas_limit) > u128::from(self.header.gas_limit) {
            return refuse(CheckId::BlockGas, format!("block {number}: the gas limits would exceed the block's"));
        }
        // Recovered only now, after the cheaper checks above passed.
        let authorities: Vec<Address> = tx.authorities.iter().collect();
        if self.authorities.contains(&from)
            || authorities
                .iter()
                .any(|authority| *authority == from || self.senders.contains_key(authority))
        {
            return refuse(
                CheckId::AuthorityIsSender,
                format!("block {number}: an authority of the block would also be a sender"),
            );
        }
        let mut track = match self.senders.get(&from) {
            Some(track) => *track,
            None => {
                let state = read(&from).map_err(Ok)?.unwrap_or_default();
                if state.has_code() {
                    return refuse(CheckId::SenderCode, format!("block {number}: sender {from} has code"));
                }
                SenderTrack {
                    next_nonce: state.nonce,
                    balance: state.balance,
                    cost: U256::ZERO,
                }
            }
        };
        if tx.nonce != track.next_nonce {
            return refuse(
                CheckId::Nonce,
                format!("block {number}: sender {from} nonce {}, expected {}", tx.nonce, track.next_nonce),
            );
        }
        match worst_case(tx).and_then(|cost| track.cost.checked_add(cost)) {
            Some(cost) if cost <= track.balance => track.cost = cost,
            _ => {
                return refuse(
                    CheckId::Balance,
                    format!("block {number}: sender {from} worst case exceeds its parent balance"),
                );
            }
        }
        track.next_nonce += 1;
        Ok(Admitted {
            sender: from,
            gas_limit: tx.gas_limit,
            track,
            authorities,
        })
    }

    /// Records an admitted transaction the builder included.
    pub fn commit(&mut self, admitted: Admitted) {
        self.block_gas += admitted.gas_limit;
        self.included += 1;
        self.senders.insert(admitted.sender, admitted.track);
        self.authorities.extend(admitted.authorities);
    }
}

/// The outcome of a deferred proposal check (design 3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredCheck {
    /// The carried fields are this node's result for the parent and every
    /// transaction is includable: the block may get the Round-1 vote before
    /// its import completes.
    Checked,
    /// Not decidable yet (the parent's result or post-state is not here):
    /// the vote waits for the block's import instead.
    Retry(String),
    /// The block is refused; the Round-1 vote is withheld. A refusal by the
    /// includability rule reads `"<check id>: ..."` ([`CheckId::of_reason`]).
    Refused(String),
    /// This execution layer cannot check (not a Profile-1 node).
    Unsupported,
}

impl DeferredCheck {
    /// The rule's check id of a refusal.
    pub fn check_id(&self) -> Option<CheckId> {
        match self {
            Self::Refused(reason) => CheckId::of_reason(reason),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// [`recover_authority`] calls on this thread (the check runs on the
        /// caller's thread).
        pub(super) static AUTHORITY_RECOVERIES: std::cell::Cell<u64> =
            const { std::cell::Cell::new(0) };
    }

    const CHAIN: u64 = 1144;

    fn address(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    /// A 21000-gas EIP-1559 transfer (tip 1, fee cap 1 gwei).
    fn transfer(from: Address, nonce: u64, to: Address, value: u64) -> PlanTx {
        PlanTx {
            tx_type: 2,
            chain_id: Some(CHAIN),
            sender: Ok(from),
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: Some(1),
            to: Some(to),
            value: U256::from(value),
            input: Default::default(),
            access_list: None,
            authorizations: 0,
            authorities: Authorities::default(),
        }
    }

    fn header(gas_limit: u64, base_fee: u64) -> PlanHeader {
        PlanHeader {
            number: 10,
            gas_limit,
            base_fee: Some(base_fee),
            chain_id: CHAIN,
            pq_limit: 0,
            amsterdam: true,
        }
    }

    fn ok(txs: Vec<PlanTx>) -> Vec<BlockTx> {
        txs.into_iter().map(Ok).collect()
    }

    fn rich(_: &Address) -> Result<Option<SenderState>, ()> {
        Ok(Some(SenderState {
            nonce: 0,
            balance: U256::MAX >> 1,
            code_hash: None,
        }))
    }

    fn id(result: Result<(), Result<(), Refusal>>) -> (CheckId, Option<usize>) {
        match result {
            Err(Err(refusal)) => (refusal.id, refusal.index),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ids_round_trip_in_the_draft_order() {
        let draft = [
            "tx_decode", "tx_type", "chain_id", "signature", "priority_fee_above_fee_cap",
            "fee_cap_below_base_fee", "empty_authorization_list", "initcode_size", "nonce_max",
            "intrinsic_gas", "floor_gas", "execution_gas_cap", "block_gas", "authority_is_sender",
            "sender_code", "nonce", "balance",
        ];
        let ours: Vec<&str> = CheckId::ORDER[11..].iter().map(|id| id.as_str()).collect();
        assert_eq!(ours, draft);
        for id in CheckId::ORDER {
            assert_eq!(CheckId::from_id(id.as_str()), Some(id));
            let refused = DeferredCheck::Refused(Refusal::new(id, None, "x").to_string());
            assert_eq!(refused.check_id(), Some(id));
        }
        assert_eq!(DeferredCheck::Refused("state_root: no".into()).check_id(), None);
    }

    /// No credit: a sender paid earlier in the block is judged on its parent
    /// balance alone (draft section 4; this inverts the gov5 port's credit).
    #[test]
    fn no_in_block_credit() {
        let (payer, spender, sink) = (address(0xa1), address(0xa2), address(0xcc));
        let one = U256::from(21_000u64 * 1_000_000_000 + 1);
        let txs = ok(vec![
            transfer(payer, 0, spender, 1_000_000_000_000_000_000),
            transfer(spender, 0, sink, 1),
        ]);
        let state = move |who: &Address| -> Result<Option<SenderState>, ()> {
            Ok((*who == payer).then_some(SenderState {
                nonce: 0,
                balance: U256::from(10u64).pow(U256::from(20)),
                code_hash: None,
            }))
        };
        assert_eq!(id(check_block(header(21_000 * 10, 1), &txs, state)), (CheckId::Balance, Some(1)));
        // The spender funded at the parent: accepted.
        let funded = move |who: &Address| -> Result<Option<SenderState>, ()> {
            Ok(Some(SenderState { nonce: 0, balance: if *who == payer { U256::MAX >> 1 } else { one }, code_hash: None }))
        };
        assert_eq!(check_block(header(21_000 * 10, 1), &txs, funded), Ok(()));
    }

    #[test]
    fn authorities_and_code() {
        let (a, b, c) = (address(0xa1), address(0xb2), address(0xc3));
        let mut set_code = transfer(b, 0, c, 0);
        set_code.tx_type = 4;
        set_code.gas_limit = 100_000;
        set_code.authorizations = 1;
        set_code.authorities = vec![a].into();
        let hdr = header(1_000_000, 1);
        // Either order, and self-sponsored.
        let both = ok(vec![set_code.clone(), transfer(a, 0, c, 1)]);
        assert_eq!(id(check_block(hdr, &both, rich)), (CheckId::AuthorityIsSender, Some(0)));
        let reverse = ok(vec![transfer(a, 0, c, 1), set_code.clone()]);
        assert_eq!(id(check_block(hdr, &reverse, rich)), (CheckId::AuthorityIsSender, Some(1)));
        let mut own = set_code.clone();
        own.authorities = vec![b].into();
        assert_eq!(id(check_block(hdr, &ok(vec![own]), rich)), (CheckId::AuthorityIsSender, Some(0)));
        // A relayed authorization alone is fine.
        assert_eq!(check_block(hdr, &ok(vec![set_code]), rich), Ok(()));
        // Code, a delegation included, refuses at the sender's first tx.
        let coded = |_: &Address| -> Result<Option<SenderState>, ()> {
            Ok(Some(SenderState { nonce: 0, balance: U256::MAX, code_hash: Some(B256::repeat_byte(1)) }))
        };
        assert_eq!(id(check_block(hdr, &ok(vec![transfer(a, 1, c, 1)]), coded)), (CheckId::SenderCode, Some(0)));
    }

    #[test]
    fn gas_rules() {
        let (a, c) = (address(0xa1), address(0xc3));
        let hdr = header(480_000_000, 1);
        let mut floor = transfer(a, 0, c, 0);
        floor.input = vec![0xff; 256].into();
        // Intrinsic 15,000 + 16 x 256; floor 15,000 + 64 x 256.
        floor.gas_limit = 15_000 + 64 * 256;
        assert_eq!(check_block(hdr, &ok(vec![floor.clone()]), rich), Ok(()));
        floor.gas_limit -= 1;
        assert_eq!(id(check_block(hdr, &ok(vec![floor.clone()]), rich)), (CheckId::FloorGas, Some(0)));
        floor.gas_limit = 15_000 + 16 * 256 - 1;
        assert_eq!(id(check_block(hdr, &ok(vec![floor.clone()]), rich)), (CheckId::IntrinsicGas, Some(0)));
        // The 2^24 cap binds max(intrinsic, floor), not the gas limit.
        let mut big = transfer(a, 0, c, 0);
        big.gas_limit = 40_000_000;
        big.input = vec![0; ((EXECUTION_GAS_CAP - 15_000) / 64) as usize].into();
        assert_eq!(check_block(hdr, &ok(vec![big.clone()]), rich), Ok(()));
        big.input = vec![0; ((EXECUTION_GAS_CAP - 15_000) / 64 + 1) as usize].into();
        assert_eq!(id(check_block(hdr, &ok(vec![big]), rich)), (CheckId::ExecutionGasCap, Some(0)));
        // Block gas is the sum, after stage 1 of every transaction.
        let mut fat = vec![transfer(a, 0, c, 0), transfer(a, 1, c, 0), transfer(a, 2, c, 0)];
        for tx in &mut fat {
            tx.gas_limit = 170_000_000;
        }
        assert_eq!(id(check_block(hdr, &ok(fat.clone()), rich)), (CheckId::BlockGas, None));
        fat[2].max_priority_fee_per_gas = Some(u128::MAX);
        assert_eq!(id(check_block(hdr, &ok(fat), rich)), (CheckId::PriorityFeeAboveFeeCap, Some(2)));
        // Nonce 2^64-1 is stateless.
        let mut max = transfer(a, u64::MAX, c, 0);
        max.chain_id = Some(CHAIN);
        assert_eq!(id(check_block(hdr, &ok(vec![max]), rich)), (CheckId::NonceMax, Some(0)));
        // A sum beyond U256 refuses as balance, never wraps.
        let mut huge = transfer(a, 0, c, 0);
        huge.value = U256::MAX;
        assert_eq!(id(check_block(hdr, &ok(vec![huge]), rich)), (CheckId::Balance, Some(0)));
    }

    #[test]
    fn stage_order() {
        let (a, c) = (address(0xa1), address(0xc3));
        let hdr = header(480_000_000, 1);
        let mut low = transfer(a, 0, c, 0);
        low.max_fee_per_gas = 0;
        let mut wrong_chain = transfer(a, 1, c, 0);
        wrong_chain.chain_id = Some(1);
        assert_eq!(id(check_block(hdr, &ok(vec![low.clone(), wrong_chain]), rich)), (CheckId::ChainId, Some(1)));
        let txs = vec![Ok(low), Err("bad rlp".to_string())];
        assert_eq!(id(check_block(hdr, &txs, rich)), (CheckId::TxDecode, Some(1)));
        let mut legacy = transfer(a, 0, c, 0);
        legacy.tx_type = 0;
        legacy.chain_id = None;
        legacy.max_priority_fee_per_gas = None;
        assert_eq!(id(check_block(hdr, &ok(vec![legacy]), rich)), (CheckId::ChainId, Some(0)));
        // A read error is not a refusal.
        let failing = |_: &Address| -> Result<Option<SenderState>, &str> { Err("io") };
        assert_eq!(check_block(hdr, &ok(vec![transfer(a, 0, c, 1)]), failing), Err(Ok("io")));
    }

    /// The builder's filter admits exactly a set the check passes; a refused
    /// transaction leaves no trace.
    #[test]
    fn builder_filter_matches_the_check() {
        let (a, b, c) = (address(0xa1), address(0xb2), address(0xc3));
        let one = U256::from(21_000u64 * 1_000_000_000 + 1);
        let hdr = header(21_000 * 4 + 100_000 - 1, 1);
        let balances = move |who: &Address| -> Result<Option<SenderState>, ()> {
            Ok(Some(SenderState {
                nonce: 0,
                balance: if *who == a { one + one - U256::from(1) } else if *who == b { one * U256::from(10) } else { U256::ZERO },
                code_hash: None,
            }))
        };
        let one_tx = 21_000u64 * 1_000_000_000 + 1;
        let mut auth_of_a = transfer(b, 1, c, 0);
        auth_of_a.tx_type = 4;
        auth_of_a.gas_limit = 100_000;
        auth_of_a.authorizations = 1;
        auth_of_a.authorities = vec![a].into();
        let mut auth_of_c = auth_of_a.clone();
        auth_of_c.authorities = vec![c].into();
        let candidates = [
            transfer(a, 0, b, 1),      // admitted
            transfer(a, 1, b, 1),      // a's worst case for two exceeds its balance
            transfer(b, 0, c, one_tx), // admitted: pays c
            transfer(c, 0, a, 1),      // no credit: c has nothing at the parent
            auth_of_a,                 // a is a sender
            auth_of_c,                 // admitted: c sends nothing
            transfer(c, 0, a, 1),      // c is an authority now
            transfer(b, 3, a, 1),      // nonce gap
            transfer(b, 2, a, 1),      // admitted
            transfer(b, 3, a, 1),      // the sum of gas limits is full
        ];
        let mut filter = IncludabilityFilter::new(hdr);
        let mut included = Vec::new();
        let mut verdicts = Vec::new();
        for tx in &candidates {
            match filter.admit(tx, balances) {
                Ok(admitted) => {
                    filter.commit(admitted);
                    included.push(Ok(tx.clone()));
                    verdicts.push(None);
                }
                Err(Err(refusal)) => verdicts.push(Some(refusal.id)),
                Err(Ok(())) => unreachable!(),
            }
        }
        use CheckId::*;
        assert_eq!(
            verdicts,
            [None, Some(Balance), None, Some(Balance), Some(AuthorityIsSender), None, Some(AuthorityIsSender), Some(Nonce), None, Some(BlockGas)]
        );
        assert_eq!(check_block(hdr, &included, balances), Ok(()), "the built block passes the check");
    }

    /// gov5 `IntrinsicGas` under Amsterdam (EIP-2780) and before it.
    #[test]
    fn intrinsic_gas_table() {
        let call = |data: &'static [u8], value: bool, self_transfer: bool| IntrinsicInput {
            data,
            access_list: None,
            authorizations: 0,
            create: false,
            has_value: value,
            self_transfer,
        };
        let create = |data: &'static [u8]| IntrinsicInput { create: true, ..call(data, false, false) };
        let pre = IntrinsicRules { glamsterdam: false, ..IntrinsicRules::ALL };
        let all = IntrinsicRules::ALL;
        let cases: Vec<(&str, IntrinsicInput<'_>, IntrinsicRules, u64)> = vec![
            ("transfer", call(b"", true, false), all, 21_000),
            ("call without value", call(b"", false, false), all, 15_000),
            ("self-transfer", call(b"", true, true), all, 12_000),
            ("create", create(b""), all, 24_000),
            ("create with init code", create(&[1, 0, 2]), all, 24_000 + 16 * 2 + 4 + 2),
            ("data", call(&[0, 0, 7], true, false), all, 21_000 + 8 + 16),
            ("access list", IntrinsicInput { access_list: Some((1, 2)), ..call(b"", true, false) }, all, 21_000 + 2_900 + 20 * 64 + 2 * (2_000 + 32 * 64)),
            ("authorizations", IntrinsicInput { authorizations: 2, ..call(b"", false, false) }, all, 15_000 + 2 * 7_816),
            ("pre-Amsterdam transfer", call(b"", true, false), pre, 21_000),
            ("pre-Amsterdam self-transfer", call(b"", true, true), pre, 21_000),
            ("pre-Amsterdam create", create(&[1]), pre, 53_000 + 16 + 2),
            ("pre-Amsterdam access list", IntrinsicInput { access_list: Some((1, 2)), ..call(b"", true, false) }, pre, 21_000 + 2_400 + 2 * 1_900),
            ("pre-Amsterdam authorizations", IntrinsicInput { authorizations: 2, ..call(b"", false, false) }, pre, 21_000 + 2 * 25_000),
        ];
        for (name, input, rules, expected) in cases {
            assert_eq!(intrinsic_gas(input, rules), Ok(expected), "{name}");
        }
        // No wrap: an access list beyond u64 is an overflow, not a small sum.
        let huge = IntrinsicInput { access_list: Some((u64::MAX / 1000, 0)), ..call(b"", true, false) };
        assert_eq!(intrinsic_gas(huge, all), Err(GAS_UINT_OVERFLOW));
        assert_eq!(floor_gas(huge), None);
        // The floor: base + 64 per calldata byte (zero or not) and access-list byte.
        assert_eq!(floor_gas(call(&[0, 7], false, false)), Some(15_000 + 128));
        assert_eq!(floor_gas(IntrinsicInput { access_list: Some((1, 1)), ..call(b"", true, false) }), Some(21_000 + 52 * 64));
        assert_eq!(floor_gas(create(&[1; 33])), Some(24_000 + 33 * 64));
    }

    /// An EIP-7702 tuple signed by the key `seed` repeated, and its
    /// authority.
    fn signed_tuple(seed: u8) -> (alloy_eips::eip7702::SignedAuthorization, Address) {
        let auth = alloy_eips::eip7702::Authorization {
            chain_id: U256::from(CHAIN),
            address: address(0xde),
            nonce: 0,
        };
        let key = secp256k1::SecretKey::from_secret_bytes([seed; 32]).expect("key");
        let digest = secp256k1::Message::from_digest(auth.signature_hash().0);
        let (id, compact) =
            secp256k1::ecdsa::RecoverableSignature::sign_ecdsa_recoverable(digest, &key)
                .serialize_compact();
        let signature = alloy_primitives::Signature::new(
            U256::from_be_slice(&compact[..32]),
            U256::from_be_slice(&compact[32..]),
            id == secp256k1::ecdsa::RecoveryId::One,
        );
        let signed = auth.into_signed(signature);
        let authority = recover_authority(&signed).expect("the tuple recovers");
        (signed, authority)
    }

    fn recoveries() -> u64 {
        AUTHORITY_RECOVERIES.with(std::cell::Cell::get)
    }

    /// The plan with lazy authorities, the recoveries it made, and the
    /// verdict of the same block with every authority recovered up front
    /// (the order before the deferral): the two verdicts must be equal.
    fn plan_lazily(hdr: PlanHeader, txs: &[PlanTx]) -> (Result<Plan, Refusal>, u64) {
        let eager: Vec<BlockTx> = txs
            .iter()
            .map(|tx| {
                let mut tx = tx.clone();
                tx.authorities = Authorities::Recovered(tx.authorities.iter().collect());
                Ok(tx)
            })
            .collect();
        let eager = deferred_tx_plan(hdr, &eager);
        let before = recoveries();
        let lazy = deferred_tx_plan(hdr, &ok(txs.to_vec()));
        let made = recoveries() - before;
        assert_eq!(lazy, eager, "the deferral changes no verdict");
        (lazy, made)
    }

    /// A block a cheap stateless stage (0 to 2) refuses recovers no
    /// EIP-7702 authority; stage 3 recovers only up to its first hit; the
    /// builder's filter recovers none for a candidate its cheaper checks
    /// refuse. Each verdict equals the eager one, id, index and text.
    #[test]
    fn cheap_refusals_recover_no_authority() {
        let (sponsor, sink) = (address(0xb2), address(0xc3));
        let tuples: Vec<_> = (1..=3).map(signed_tuple).collect();
        let mut set_code = transfer(sponsor, 0, sink, 0);
        set_code.tx_type = 4;
        set_code.gas_limit = 200_000;
        set_code.authorizations = tuples.len() as u64;
        set_code.authorities =
            Authorities::Signed(tuples.iter().map(|(tuple, _)| tuple.clone()).collect());
        let hdr = header(1_000_000, 1);
        // `plan_tx`, the vote path's and the builder's view, recovers none.
        let envelope = {
            use alloy_consensus::SignableTransaction as _;
            use alloy_eips::{Decodable2718 as _, Encodable2718 as _};
            let tx = alloy_consensus::TxEip7702 {
                chain_id: CHAIN,
                gas_limit: 200_000,
                max_fee_per_gas: 1_000_000_000,
                max_priority_fee_per_gas: 1,
                to: sink,
                authorization_list: tuples.iter().map(|(tuple, _)| tuple.clone()).collect(),
                ..Default::default()
            };
            let signature = signed_tuple(9).0.signature().expect("a signature");
            let raw = alloy_consensus::TxEnvelope::from(tx.into_signed(signature)).encoded_2718();
            n42_tx_types::N42TxEnvelope::decode_2718_exact(&raw).expect("decodes")
        };
        let before = recoveries();
        let planned = plan_tx(&envelope, Ok(sponsor));
        assert_eq!(recoveries() - before, 0);
        assert_eq!(planned.authorities, set_code.authorities);
        let refused = |result: (Result<Plan, Refusal>, u64)| match result {
            (Err(refusal), made) => (refusal.id, refusal.index, made),
            other => panic!("{other:?}"),
        };

        // Stage 1 at a later index (fee cap below the base fee).
        let mut cheap = transfer(address(0xa5), 0, sink, 1);
        cheap.max_fee_per_gas = 0;
        cheap.max_priority_fee_per_gas = Some(0);
        let txs = [set_code.clone(), cheap];
        assert_eq!(refused(plan_lazily(hdr, &txs)), (CheckId::FeeCapBelowBaseFee, Some(1), 0));
        // Stage 0 at a later index (the sender does not recover).
        let mut unsigned = transfer(address(0xa5), 0, sink, 1);
        unsigned.sender = Err("bad signature".into());
        let txs = [set_code.clone(), unsigned];
        assert_eq!(refused(plan_lazily(hdr, &txs)), (CheckId::Signature, Some(1), 0));
        // Stage 2 (the sum of gas limits).
        let txs = [set_code.clone(), transfer(address(0xa5), 0, sink, 1)];
        assert_eq!(refused(plan_lazily(header(200_000, 1), &txs)), (CheckId::BlockGas, None, 0));

        // Stage 3: the second authority sends in the block; the third tuple
        // is never recovered.
        let txs = [set_code.clone(), transfer(tuples[1].1, 0, sink, 1)];
        assert_eq!(refused(plan_lazily(hdr, &txs)), (CheckId::AuthorityIsSender, Some(0), 2));
        // A block that passes recovers every tuple once.
        let passing = [set_code.clone(), transfer(address(0xa5), 0, sink, 1)];
        let (plan, made) = plan_lazily(hdr, &passing);
        assert!(plan.is_ok());
        assert_eq!(made, 3);

        // The builder's filter: a candidate refused by a cheaper check
        // recovers nothing; an admitted one recovers its tuples once.
        let filter = IncludabilityFilter::new(header(100_000, 1));
        let before = recoveries();
        let verdict = filter.admit(&set_code, rich).map(|_| ());
        assert_eq!(verdict.map_err(|e| e.map_err(|r| r.id)), Err(Err(CheckId::BlockGas)));
        assert_eq!(recoveries() - before, 0);
        let filter = IncludabilityFilter::new(hdr);
        let before = recoveries();
        assert!(filter.admit(&set_code, rich).is_ok());
        assert_eq!(recoveries() - before, 3);
    }
}
