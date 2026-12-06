//! Light client proof v1 verifier (n42-rs `docs/spec/LIGHT_CLIENT_PROOF_V1.md`,
//! draft 3, sha256 `1807d176…cff7`): a pure library check that a Profile-1
//! header is final under a pinned genesis validator set, and that optional
//! account and storage values are in the state such a header commits to.
//!
//! [`verify_lc_proof_v1`] runs section 4 in order and refuses with a
//! [`LcProofError`] whose [`LcProofError::tag`] is the section 6 tag. It has
//! no I/O and depends on no network or consensus crate: the QC codec and the
//! H2-v4 signature core are in `n42-primitives`, the `commit_qc/1` payload
//! and the strict Profile-1 chain check in `n42-chainspec`, and the QMDB
//! proof and `MarshalV2` decode in `n42-twig-core`. The signature path is
//! [`signature`] (see its module doc).
//!
//! What a verified proof does not give (section 4, after step 8): no
//! freshness (a final header is not the tip), and the pins must come from
//! the app build, never from the node being queried. QMDB proves membership
//! only: a missing proof is "unknown", never "zero" or "absent".
//!
//! Trust assumption (section 1): the pinned keys are not checked for proof
//! of possession, here or by consensus, and the H2-v4 aggregate is the POP
//! ciphersuite's FastAggregateVerify. A rogue key in the pinned set could
//! forge a QC alone. The app must pin exactly the keys of the chain's genesis
//! validator set, from its build, never keys supplied at run time.
//!
//! Phone signing (section 5) is two phases on top of this, in spec order
//! (n42-b2 API ruling): [`prepare_receipt`] (the proof for H+1, the parent
//! link, the transactions root, an early record check; returns the only
//! transaction list the app may execute) and Finish
//! ([`PreparedReceipt::check_receipts_root`], then the durable record write
//! and the signature, which are n42-mobile-ffi's in plan step 3).

mod prepare;
mod signature;
mod state;

pub use prepare::{
    PrepareError, PreparedReceipt, ReceiptAuthorization, ReceiptPacket, SigningFloor,
    SigningRecordView, prepare_receipt, transactions_root_2718,
};

use alloy_primitives::{Address, B256, U256};
use n42_chainspec::profile1::Profile1Header;
use n42_chainspec::profile1::commit_qc::{
    CommitQcPayload, MAX_COMMIT_QC_HEADERS, Profile1ChainError, check_profile1_commit_qc_chain,
};
use n42_primitives::BlsPublicKey;
use n42_primitives::bls::BlsError;
use n42_primitives::bls::SignatureFormatError;
use n42_primitives::consensus::H2V4ChainIdentity;
use n42_primitives::consensus::h2_qc::{H2_QC_MAX_VALIDATORS, H2QcWireError, decode_h2_qc};
use n42_twig_core::qmdb_compat::QmdbProofCodecError;

/// The container magic, `"N42L"`.
pub const LC_PROOF_MAGIC: [u8; 4] = *b"N42L";
/// Scheme 1: BLS12-381 min-pk, the H2-v4 POP ciphersuite, the fixed genesis
/// set. Scheme 0 is reserved as invalid; any other byte is a later version.
pub const LC_PROOF_SCHEME_V1: u8 = 0x01;
/// `magic 4 || scheme 1 || chain_id 8 || genesis_hash 32 || changes_hash 32`.
const FIXED_LEN: usize = 4 + 1 + 8 + 32 + 32;

/// What the verifier trusts: `chain_id`, the genesis hash `G` and the genesis
/// validator set in genesis order. They MUST come from the app build, never
/// from the node being queried.
#[derive(Clone, Debug)]
pub struct LcProofPins {
    chain_id: u64,
    genesis_hash: B256,
    validators: Vec<BlsPublicKey>,
    quorum: usize,
}

/// Why pins are unusable.
#[derive(Debug, thiserror::Error)]
pub enum LcPinsError {
    #[error("the pinned validator set is empty")]
    EmptySet,
    #[error("the pinned validator set has {0} keys, more than a bitmap can name")]
    TooManyValidators(usize),
    #[error("pinned key {index} is not a valid BLS12-381 G1 key: {error}")]
    InvalidKey { index: usize, error: BlsError },
    /// The same key twice would count twice toward the quorum.
    #[error("pinned key {index} repeats key {first}")]
    DuplicateKey { index: usize, first: usize },
}

impl LcProofPins {
    /// Pins a chain. Every key is validated once here (on the curve, in the
    /// subgroup, not the identity), so the aggregate check may skip it.
    /// `f = floor((n-1)/3)` and the quorum is `q = n - f`.
    pub fn new(
        chain_id: u64,
        genesis_hash: B256,
        validators: Vec<BlsPublicKey>,
    ) -> Result<Self, LcPinsError> {
        if validators.is_empty() {
            return Err(LcPinsError::EmptySet);
        }
        if validators.len() > H2_QC_MAX_VALIDATORS {
            return Err(LcPinsError::TooManyValidators(validators.len()));
        }
        let mut seen = std::collections::HashMap::with_capacity(validators.len());
        for (index, key) in validators.iter().enumerate() {
            key.validate()
                .map_err(|error| LcPinsError::InvalidKey { index, error })?;
            if let Some(&first) = seen.get(&key.to_bytes()) {
                return Err(LcPinsError::DuplicateKey { index, first });
            }
            seen.insert(key.to_bytes(), index);
        }
        let n = validators.len();
        let quorum = n - (n - 1) / 3;
        Ok(Self {
            chain_id,
            genesis_hash,
            validators,
            quorum,
        })
    }

    /// [`Self::new`] from 48-byte compressed keys.
    pub fn from_key_bytes(
        chain_id: u64,
        genesis_hash: B256,
        keys: &[[u8; 48]],
    ) -> Result<Self, LcPinsError> {
        let validators = keys
            .iter()
            .enumerate()
            .map(|(index, bytes)| {
                BlsPublicKey::from_bytes(bytes)
                    .map_err(|error| LcPinsError::InvalidKey { index, error })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(chain_id, genesis_hash, validators)
    }

    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    pub const fn genesis_hash(&self) -> B256 {
        self.genesis_hash
    }

    pub fn validators(&self) -> &[BlsPublicKey] {
        &self.validators
    }

    /// `q = n - floor((n-1)/3)`.
    pub const fn quorum(&self) -> usize {
        self.quorum
    }

    fn identity(&self) -> H2V4ChainIdentity {
        H2V4ChainIdentity {
            chain_id: self.chain_id,
            genesis_hash: self.genesis_hash,
        }
    }
}

/// One header the proof shows final. Built only by [`verify_lc_proof_v1`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalHeader {
    hash: B256,
    header: Profile1Header,
}

impl FinalHeader {
    /// keccak256 of the header's RLP as carried in the proof.
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    pub const fn header(&self) -> &Profile1Header {
        &self.header
    }
}

/// A value the proof shows is in `headers[anchor].stateRoot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenState {
    /// Index into [`VerifiedLcProof::headers`].
    pub anchor: u16,
    /// `headers[anchor].number`; the state is the one after block
    /// `anchor_number - 1` (deferred execution at depth 1).
    pub anchor_number: u64,
    pub address: Address,
    pub value: ProvenValue,
    /// The QMDB leaf value as proven (MarshalV2 or the 32-byte slot).
    pub raw_value: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvenValue {
    /// An all-empty leaf decodes to `{ nonce: 0, balance: 0, code_hash:
    /// None }`, the value the node reads as an absent account (EIP-161): the
    /// API does not tell empty from absent.
    Account {
        nonce: u64,
        balance: U256,
        /// `None` for an account without code.
        code_hash: Option<B256>,
    },
    Storage {
        slot: B256,
        /// The 32-byte big-endian slot value.
        value: B256,
    },
}

/// A proof that passed section 4. Built only by [`verify_lc_proof_v1`]: the
/// fields are private, so holding one means the proof verified.
///
/// ```compile_fail
/// fn forge(p: &mut n42_mobile::VerifiedLcProof) {
///     p.qc_view = 1;
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedLcProof {
    qc_view: u64,
    /// The headers above the target, the QC's block first (empty when the
    /// QC names the target itself).
    above: Vec<FinalHeader>,
    /// The target T, the last header; a proof always has one.
    target: FinalHeader,
    state: Vec<ProvenState>,
}

impl VerifiedLcProof {
    /// The CommitQC's view.
    pub const fn qc_view(&self) -> u64 {
        self.qc_view
    }

    /// Every header the proof carries, all final: the QC's block first, each
    /// later one the parent of the one before; the last is [`Self::target`].
    pub fn headers(&self) -> impl DoubleEndedIterator<Item = &FinalHeader> + '_ {
        self.above.iter().chain(std::iter::once(&self.target))
    }

    /// The number of headers (at least 1).
    pub fn header_count(&self) -> usize {
        self.above.len() + 1
    }

    /// The target T: the last (lowest) header.
    pub const fn target(&self) -> &FinalHeader {
        &self.target
    }

    /// The proven state values, in proof order.
    pub fn state(&self) -> &[ProvenState] {
        &self.state
    }
}

/// A `format` fault: the bytes are not a well-formed proof for the pins.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FormatError {
    #[error("proof is truncated at {0}")]
    Truncated(&'static str),
    #[error("magic is not N42L")]
    Magic,
    #[error("scheme {0:#04x} is not 0x01")]
    Scheme(u8),
    #[error("chain_id {0} is not the pinned one")]
    ChainId(u64),
    #[error("genesis hash {0} is not the pinned one")]
    Genesis(B256),
    #[error("commit_qc payload: {0}")]
    Payload(String),
    #[error("QC wire: {0}")]
    Qc(H2QcWireError),
    #[error("QC signature: {0}")]
    Signature(SignatureFormatError),
    #[error("{0}")]
    Chain(Profile1ChainError),
    #[error("state entry {entry} has kind {kind}; only 1 and 2 exist")]
    StateKind { entry: usize, kind: u8 },
    #[error("{0} trailing bytes after the last state entry")]
    TrailingBytes(usize),
}

/// A `state` fault in one state entry.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StateError {
    #[error("anchor {anchor} is not below the header count {headers}")]
    AnchorOutOfRange { anchor: u16, headers: usize },
    #[error("QMDB proof does not decode: {0}")]
    Decode(QmdbProofCodecError),
    #[error("the proven leaf's active bit is clear")]
    InactiveLeaf,
    #[error("the proof does not verify for the key under the anchor's stateRoot")]
    NotProven,
    #[error("account leaf is not a canonical MarshalV2 encoding")]
    AccountLeaf,
    #[error("storage value is {0} bytes, not 32")]
    StorageValueLength(usize),
}

/// Why a proof is refused. Each variant is one section 6 tag
/// ([`Self::tag`]); a proof with several defects gets one of them.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LcProofError {
    /// `format`: framing, pins, strict decoding, signature encoding, sentinels.
    #[error("format: {0}")]
    Format(FormatError),
    /// `rule_a`: a non-zero `changes_hash` (refused before any pairing).
    #[error("rule_a: changes_hash is not zero")]
    RuleA,
    /// `bitmap`: the signer bitmap is not canonical for the pinned n.
    #[error("bitmap: signer bitmap is not canonical for {expected} validators")]
    Bitmap { expected: usize },
    /// `quorum`: fewer than `q` signers (no signer at all included).
    #[error("quorum: {actual} signers, quorum is {required}")]
    Quorum { actual: usize, required: usize },
    /// `bad_signature`: the aggregate does not verify in the Commit domain.
    #[error("bad_signature: the aggregate does not verify over the Commit preimage")]
    BadSignature,
    /// `prepare_domain`: the aggregate verifies only in the Vote domain (a
    /// PrepareQC, not finality).
    #[error("prepare_domain: the QC is signed in the Vote domain")]
    PrepareDomain,
    /// `link`: the headers do not chain to the QC's block, or header 0's view
    /// is above the QC's (or unreadable).
    #[error("link: {0}")]
    Link(Profile1ChainError),
    /// `state`: a state entry does not prove its value.
    #[error("state: entry {entry}: {error}")]
    State { entry: usize, error: StateError },
}

impl LcProofError {
    /// The section 6 tag.
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Format(_) => "format",
            Self::RuleA => "rule_a",
            Self::Bitmap { .. } => "bitmap",
            Self::Quorum { .. } => "quorum",
            Self::BadSignature => "bad_signature",
            Self::PrepareDomain => "prepare_domain",
            Self::Link(_) => "link",
            Self::State { .. } => "state",
        }
    }
}

/// A bounded little-endian reader over the container framing.
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], LcProofError> {
        if self.rest.len() < n {
            return Err(LcProofError::Format(FormatError::Truncated(what)));
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self, what: &'static str) -> Result<[u8; N], LcProofError> {
        Ok(self.take(N, what)?.try_into().expect("length checked"))
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, LcProofError> {
        Ok(u16::from_le_bytes(self.array(what)?))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, LcProofError> {
        Ok(u32::from_le_bytes(self.array(what)?))
    }
}

/// Verifies a `LightClientProofV1` (section 4) against the pins.
///
/// Order: (1) magic, scheme, chain_id and genesis pins; (2) Rule A, before
/// any pairing; (3) strict decoding of the whole container, the QC wire, the
/// signer bitmap and the signature point; (4) the strict Profile-1 header
/// chain and `view(headers[0]) <= qc.view`; (5-7) quorum and the
/// Commit-domain aggregate; (9) each state entry. On success every header is
/// final.
pub fn verify_lc_proof_v1(
    bytes: &[u8],
    pins: &LcProofPins,
) -> Result<VerifiedLcProof, LcProofError> {
    let format = LcProofError::Format;

    // Step 1: the fixed fields and the pins.
    let mut r = Reader { rest: bytes };
    if r.take(4, "magic")? != LC_PROOF_MAGIC {
        return Err(format(FormatError::Magic));
    }
    let scheme = r.take(1, "scheme")?[0];
    if scheme != LC_PROOF_SCHEME_V1 {
        return Err(format(FormatError::Scheme(scheme)));
    }
    let chain_id = u64::from_le_bytes(r.array("chain_id")?);
    if chain_id != pins.chain_id {
        return Err(format(FormatError::ChainId(chain_id)));
    }
    let genesis_hash = B256::from(r.array::<32>("genesis_hash")?);
    if genesis_hash != pins.genesis_hash {
        return Err(format(FormatError::Genesis(genesis_hash)));
    }
    let changes_hash = B256::from(r.array::<32>("changes_hash")?);
    debug_assert_eq!(bytes.len() - r.rest.len(), FIXED_LEN);

    // Step 2: Rule A. The H2-v4 Commit message signs zero whatever hash it is
    // given, so a non-zero one is refused before any pairing.
    if changes_hash != B256::ZERO {
        return Err(LcProofError::RuleA);
    }

    // Step 3: strict decoding.
    let (payload, consumed) = CommitQcPayload::decode_prefix(r.rest, MAX_COMMIT_QC_HEADERS)
        .map_err(|error| format(FormatError::Payload(error.to_string())))?;
    r.rest = &r.rest[consumed..];
    let qc = decode_h2_qc(&payload.qc_wire).map_err(|error| match error {
        H2QcWireError::InvalidBitmap => LcProofError::Bitmap {
            expected: pins.validators.len(),
        },
        error => format(FormatError::Qc(error)),
    })?;
    signature::decode_signers(&qc, pins)?;
    let aggregate = signature::decode_aggregate(&qc)?;
    let entries = state::decode_entries(&mut r)?;
    if !r.rest.is_empty() {
        return Err(format(FormatError::TrailingBytes(r.rest.len())));
    }

    // Steps 3 (QC sentinels, header decode) and 4 (the chain, the view bound).
    let chain = check_profile1_commit_qc_chain(&qc, &payload.headers).map_err(|error| {
        if error.is_format() {
            format(FormatError::Chain(error))
        } else {
            LcProofError::Link(error)
        }
    })?;

    // Steps 5 to 7: quorum and the Commit-domain aggregate.
    signature::verify_commit_signature(&qc, &aggregate, pins)?;

    // Step 8: every header is final. Step 9: the state entries.
    let mut headers: Vec<FinalHeader> = chain
        .into_iter()
        .map(|(hash, header)| FinalHeader { hash, header })
        .collect();
    let state = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| state::verify_entry(index, entry, &headers))
        .collect::<Result<Vec<_>, _>>()?;
    // The chain check refuses an empty list; this keeps the invariant
    // without a panic path.
    let Some(target) = headers.pop() else {
        return Err(format(FormatError::Chain(Profile1ChainError::NoHeaders)));
    };
    Ok(VerifiedLcProof {
        qc_view: qc.view,
        above: headers,
        target,
        state,
    })
}

#[cfg(test)]
mod tests;
