use alloy_consensus::{
    EMPTY_OMMER_ROOT_HASH, EMPTY_ROOT_HASH, Header, Transaction, TxReceipt,
    proofs::calculate_withdrawals_root,
};
use alloy_primitives::{B256, Bloom, Bytes, U256, keccak256};
use arc_swap::ArcSwapOption;
use n42_tx_types::{Block as N42Block, N42Primitives};
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
use reth_consensus::{Consensus, ConsensusError, FullConsensus, HeaderValidator};
use reth_ethereum_consensus::EthBeaconConsensus;
use reth_execution_types::BlockExecutionResult;
use reth_primitives_traits::{Block, RecoveredBlock, SealedBlock, SealedHeader};
use std::fmt::Debug;
use std::sync::Arc;

use crate::committee_pool::SimulatedCommitteePool;
use crate::gov5_native_receipts_root;
use crate::gov5_rewards::{gov5_native_rewards_root, gov5_withdrawals_to_rewards};
use crate::validator::ValidatorSet;

/// Header semantics used when reconstructing and validating N42 blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum N42HeaderProfile {
    /// Standard Ethereum post-merge empty-ommers commitment.
    #[default]
    Ethereum,
    /// gov5 H2 custom-chain header encoding used by the preserved replay-v2 history.
    Gov5H2,
}

/// Fixed prefix written by gov5's H2 header-extra encoder.
pub const GOV5_HEADER_EXTRA_MAGIC: &[u8; 4] = b"N42H";
/// Magic plus the little-endian H2 view number.
pub const MIN_GOV5_HEADER_EXTRA_BYTES: usize = 12;
/// Defensive allocation/wire bound shared with the H2 high-TC envelope limit.
pub const MAX_GOV5_HEADER_EXTRA_BYTES: usize = 4096;

/// Structural errors in gov5's chain-specific header-extra field.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum N42HeaderProfileError {
    #[error("gov5 header extra is too short: got {0} bytes, need at least 12")]
    Gov5ExtraTooShort(usize),
    #[error("gov5 header extra exceeds 4096 bytes: got {0}")]
    Gov5ExtraTooLong(usize),
    #[error("gov5 header extra is missing the N42H magic prefix")]
    Gov5ExtraInvalidMagic,
    #[error("gov5 H2 header requires a zero ommers hash, got {0}")]
    Gov5OmmersHash(B256),
    #[error("gov5 H2 header requires current difficulty 0 or legacy replay difficulty 1, got {0}")]
    Gov5Difficulty(U256),
    #[error("gov5 replay-v2 header violates its fixed historical shape: {0}")]
    Gov5ReplayV2Shape(&'static str),
    #[error("gov5 header commits rewards root {committed} but the body's rewards derive {derived}")]
    Gov5RewardsRoot { committed: B256, derived: B256 },
}

/// Validates the bounded, hash-authenticated outer shape of gov5 H2 header extra-data.
/// QC and seal authentication remain the responsibility of the H2 finality layer.
pub fn validate_gov5_header_extra(extra_data: &[u8]) -> Result<(), N42HeaderProfileError> {
    if extra_data.len() < MIN_GOV5_HEADER_EXTRA_BYTES {
        return Err(N42HeaderProfileError::Gov5ExtraTooShort(extra_data.len()));
    }
    if extra_data.len() > MAX_GOV5_HEADER_EXTRA_BYTES {
        return Err(N42HeaderProfileError::Gov5ExtraTooLong(extra_data.len()));
    }
    if !extra_data.starts_with(GOV5_HEADER_EXTRA_MAGIC) {
        return Err(N42HeaderProfileError::Gov5ExtraInvalidMagic);
    }
    Ok(())
}

/// Validates fields that gov5 commits to the H2 block hash but standard Engine payloads omit or
/// constrain differently.
pub fn validate_gov5_h2_header(header: &Header) -> Result<(), N42HeaderProfileError> {
    if header.ommers_hash != B256::ZERO {
        return Err(N42HeaderProfileError::Gov5OmmersHash(header.ommers_hash));
    }
    if header.difficulty != U256::ZERO && header.difficulty != U256::from(1) {
        return Err(N42HeaderProfileError::Gov5Difficulty(header.difficulty));
    }
    validate_gov5_header_extra(&header.extra_data)
}

/// Validates the fixed post-merge header shape emitted by gov5 replay-v2. Consensus evidence is
/// stored beside these historical blocks rather than in `extra_data`; every optional field below
/// is therefore pinned before the block hash is accepted.
pub fn validate_gov5_replay_v2_header(header: &Header) -> Result<(), N42HeaderProfileError> {
    let invalid = |reason| Err(N42HeaderProfileError::Gov5ReplayV2Shape(reason));
    if header.ommers_hash != EMPTY_OMMER_ROOT_HASH {
        return invalid("ommers hash is not the canonical empty-list hash");
    }
    if header.difficulty != U256::ZERO {
        return invalid("difficulty is not zero");
    }
    if header.extra_data.as_ref() != [0_u8; 32] {
        return invalid("extra data is not exactly 32 zero bytes");
    }
    if header.withdrawals_root != Some(keccak256([])) {
        return invalid("empty reward-list root is not keccak(empty)");
    }
    if header.blob_gas_used != Some(0) || header.excess_blob_gas != Some(0) {
        return invalid("blob gas fields are not both zero");
    }
    if header.parent_beacon_block_root.is_none() {
        return invalid("parent consensus-evidence root is absent");
    }
    // As on Ethereum: no requests hash before Prague, and from it the
    // EIP-7685 hash of no requests (replay runs no request system calls).
    // Which of the two a given block must carry is the inner rule's to say.
    if !matches!(
        header.requests_hash,
        None | Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH)
    ) {
        return invalid("execution requests hash is not the EIP-7685 empty hash");
    }
    if header.block_access_list_hash.is_some() {
        return invalid("block access list is unsupported in replay-v2 v1 history");
    }
    Ok(())
}

/// Accepts exactly one of the two gov5 history/live shapes. The authenticated block hash selects
/// the concrete shape; this does not synthesize omitted fields or accept arbitrary hybrids.
pub fn validate_gov5_interop_header(header: &Header) -> Result<(), N42HeaderProfileError> {
    if header.extra_data.starts_with(GOV5_HEADER_EXTRA_MAGIC) {
        validate_gov5_h2_header(header)
    } else {
        validate_gov5_replay_v2_header(header)
    }
}

fn normalized_gov5_header(header: &Header) -> Result<Header, N42HeaderProfileError> {
    validate_gov5_interop_header(header)?;
    let mut normalized = header.clone();
    if validate_gov5_replay_v2_header(header).is_ok() {
        // replay-v2 encodes consensus-evidence/reward commitments in Ethereum fork fields while
        // executing the custom chain's pre-Shanghai rules. Remove only those fixed fields for the
        // inner Ethereum rule checker; the original sealed header remains hash-authenticated.
        normalized.withdrawals_root = None;
        normalized.blob_gas_used = None;
        normalized.excess_blob_gas = None;
        normalized.parent_beacon_block_root = None;
        normalized.requests_hash = None;
    } else {
        normalized.ommers_hash = EMPTY_OMMER_ROOT_HASH;
        normalized.difficulty = U256::ZERO;
        normalized.extra_data = Bytes::new();
    }
    Ok(normalized)
}

/// Resolves the validator set that should verify a QC for a given view.
/// Live gov5 H2 headers commit their reward list (carried in the body as
/// withdrawals) in the withdrawals-root slot with gov5's keccak-concat
/// derivation. Check that commitment here and hand reth's own validation the
/// Ethereum withdrawals root of the same list, so its body-vs-header rule
/// keeps guarding the body while the gov5 commitment guards the rewards.
fn normalize_gov5_rewards(
    header: &mut Header,
    body: &<N42Block as reth_primitives_traits::Block>::Body,
) -> Result<(), N42HeaderProfileError> {
    match (header.withdrawals_root, body.withdrawals.as_deref()) {
        (Some(committed), Some(withdrawals)) => {
            let rewards = gov5_withdrawals_to_rewards(withdrawals);
            let derived = gov5_native_rewards_root(&rewards);
            if derived != committed {
                return Err(N42HeaderProfileError::Gov5RewardsRoot { committed, derived });
            }
            header.withdrawals_root = Some(calculate_withdrawals_root(withdrawals));
        }
        (Some(committed), None) => {
            // An empty reward list is committed as keccak("") and the body
            // then carries no withdrawals at all.
            if committed != keccak256([]) {
                return Err(N42HeaderProfileError::Gov5RewardsRoot {
                    committed,
                    derived: keccak256([]),
                });
            }
            header.withdrawals_root = Some(EMPTY_ROOT_HASH);
        }
        (None, _) => {}
    }
    Ok(())
}

pub type ValidatorSetResolver = Arc<dyn Fn(u64) -> Option<Arc<ValidatorSet>> + Send + Sync>;

/// The Profile-1 header gate (`validate_profile1_header`: B1-B4, B8-B10,
/// B13, B14, A23) as reth's consensus hooks run it. It lives with the
/// orchestrator's import gate in `n42-consensus-service`, above this crate,
/// and is handed in through [`N42Consensus::with_profile1_header_gate`].
///
/// reth calls [`HeaderValidator::validate_header_against_parent`] on every
/// path that brings in a block: newPayload and blocks the engine downloads
/// after a forkchoice update (`spawn_convert_and_validate`), the devp2p
/// header downloaders of pipeline / backfill sync and the file client. So
/// one check there covers every reth intake path.
pub trait Profile1HeaderCheck: Send + Sync + Debug {
    /// Checks `header`, sealed by reth under `hash`, against its parent
    /// `parent`, sealed under `parent_hash`.
    fn check_header_against_parent(
        &self,
        header: &Header,
        hash: B256,
        parent: &Header,
        parent_hash: B256,
    ) -> Result<(), Profile1GateRefusal>;
}

/// Starts the text of a refusal that says nothing of the block. The engine reports only that
/// text, with the status INVALID, so whoever keeps a list of bad blocks looks for it.
pub const BLOCK_NOT_JUDGED: &str = "block not judged";

/// A refusal of the Profile-1 header gate ([`Profile1HeaderCheck`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Profile1GateRefusal {
    /// reth's header, completed with the remembered `mobileRegistryRoot`
    /// (zero when none is remembered), does not hash to the hash reth holds
    /// the block under. The block is not judged: its root may simply not be
    /// remembered yet (B11 leaves the root to the proposer, so it need not
    /// be zero) and the block can bind once its header is remembered.
    /// Retryable: [`N42Consensus::is_transient_error`] keeps it out of
    /// reth's invalid-block cache.
    #[error("{mark}: {0}", mark = BLOCK_NOT_JUDGED)]
    Unbound(String),
    /// This node has no gate on a Profile-1 chain. It takes no block then, and that says
    /// nothing of any.
    #[error("{}: no Profile-1 header gate is installed", BLOCK_NOT_JUDGED)]
    NoGate,
    /// The header breaks a Profile-1 rule: permanent.
    #[error("{0}")]
    Invalid(String),
}

/// The consensus error a Profile-1 header gate refusal becomes; its
/// [`Profile1GateRefusal`] decides whether reth caches the block as invalid.
#[derive(Clone, Debug, thiserror::Error)]
#[error("profile 1 header gate: block {number} {hash}: {refusal}")]
pub struct Profile1HeaderGateError {
    pub number: u64,
    pub hash: B256,
    pub refusal: Profile1GateRefusal,
}

impl Profile1HeaderGateError {
    /// Whether the refusal may resolve on its own (an unbound header).
    pub const fn is_transient(&self) -> bool {
        matches!(self.refusal, Profile1GateRefusal::Unbound(_))
    }
}

/// N42 consensus adapter that integrates with the reth node builder.
///
/// Wraps `EthBeaconConsensus` for standard Ethereum validation (gas limits,
/// receipt roots, etc.) and layers N42-specific HotStuff-2 validation on top:
/// - QC verification for committed blocks
/// - Validator set checks
///
/// The adapter is intentionally stateless—it validates individual blocks/headers
/// against the consensus rules. The stateful consensus engine (`ConsensusEngine`)
/// runs as a separate background task.
#[derive(Clone)]
pub struct N42Consensus<C = ChainSpec> {
    /// Inner Ethereum consensus for standard EVM rule checks.
    inner: EthBeaconConsensus<C>,
    /// Validator set for QC verification.
    /// None during initial sync when validator set is not yet loaded.
    validator_set: Arc<ArcSwapOption<ValidatorSet>>,
    /// Optional epoch-aware validator-set resolver for QC verification.
    validator_set_resolver: Option<ValidatorSetResolver>,
    /// Chain-specific header encoding. Defaults to standard Ethereum semantics.
    header_profile: N42HeaderProfile,
    /// gov5's simulated committee pool when the chain's genesis enables one:
    /// every header's `parentBeaconRoot` must then be `Blake3(parent evidence)`.
    committee_pool: Option<Arc<SimulatedCommitteePool>>,
    /// The fork schedule, for the Prague fill-in of gov5 headers.
    chain_spec: Arc<C>,
    /// The Profile-1 header gate; required on a Profile-1 chain, where a
    /// header is refused while none is installed.
    profile1_header_gate: Option<Arc<dyn Profile1HeaderCheck>>,
}

impl<C> std::fmt::Debug for N42Consensus<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("N42Consensus")
            .field("has_validator_set", &self.validator_set.load().is_some())
            .field(
                "has_validator_set_resolver",
                &self.validator_set_resolver.is_some(),
            )
            .field("header_profile", &self.header_profile)
            .field("has_committee_pool", &self.committee_pool.is_some())
            .field(
                "has_profile1_header_gate",
                &self.profile1_header_gate.is_some(),
            )
            .finish()
    }
}

impl<C> N42Consensus<C>
where
    C: EthChainSpec + EthereumHardforks,
{
    /// [`normalized_gov5_header`]. The requests hash is the header's own, as
    /// on Ethereum: a live Prague header without one fails the inner rule.
    fn normalize_header(&self, header: &Header) -> Result<Header, N42HeaderProfileError> {
        let mut normalized = normalized_gov5_header(header)?;
        if self.is_profile1_chain() {
            // Profile 1 (B10, AM1): the header carries `slotNumber` while
            // reth's Amsterdam hardfork is off on the chain spec, so the inner
            // Ethereum rules would refuse it (`SlotNumberUnexpected`). The
            // field is authenticated by the Profile-1 block hash and checked
            // (= number) by the Profile-1 header gate; the inner copy drops it.
            normalized.slot_number = None;
        }
        Ok(normalized)
    }

    /// Whether the chain is a Profile-1 chain: its genesis declares
    /// `n42Profile`. Every Profile-1 rule here keys on the chain, never on
    /// the header's shape, so a header that omits a Profile-1 element is
    /// refused ([`Self::check_profile1_slot`]) instead of being read as
    /// another layout.
    fn is_profile1_chain(&self) -> bool {
        n42_chainspec::profile1::genesis_declares_profile(self.chain_spec.genesis())
    }

    /// Profile 1 (B10, B12): every header carries `slotNumber`, equal to its
    /// number. The Profile-1 decoders and header gate enforce it on the
    /// orchestrator's paths; this is the same rule for every reth import
    /// path (engine block insert, downloaders, file import, p2p fetch).
    /// No block but genesis is earlier than `osakaTime` (AM51).
    fn check_profile1_slot(&self, header: &Header) -> Result<(), ConsensusError> {
        if header.number > 0 {
            n42_chainspec::profile1::check_profile1_block_time(
                self.chain_spec.genesis(),
                header.timestamp,
            )
            .map_err(|error| ConsensusError::other(std::io::Error::other(error.to_string())))?;
        }
        if !self.is_profile1_chain() || header.slot_number == Some(header.number) {
            return Ok(());
        }
        Err(ConsensusError::other(std::io::Error::other(format!(
            "profile 1 (B10): block {} header carries slotNumber {:?}, must carry its number",
            header.number, header.slot_number
        ))))
    }

    /// Profile 1: the header gate ([`Profile1HeaderCheck`]) on `header`
    /// against `parent`, the same `validate_profile1_header` the
    /// orchestrator's import gate runs. A Profile-1 chain without an
    /// installed gate refuses every header: a consensus built without it
    /// must not import unchecked blocks. Other chains are not checked.
    fn check_profile1_header(
        &self,
        header: &SealedHeader<Header>,
        parent: &SealedHeader<Header>,
    ) -> Result<(), ConsensusError> {
        if !self.is_profile1_chain() {
            return Ok(());
        }
        let refusal = match &self.profile1_header_gate {
            Some(gate) => gate
                .check_header_against_parent(
                    header.header(),
                    header.hash(),
                    parent.header(),
                    parent.hash(),
                )
                .err(),
            None => Some(Profile1GateRefusal::NoGate),
        };
        match refusal {
            None => Ok(()),
            Some(refusal) => Err(ConsensusError::other(Profile1HeaderGateError {
                number: header.number,
                hash: header.hash(),
                refusal,
            })),
        }
    }

    /// The Profile-1 rules on a block: [`Self::check_profile1_slot`], then
    /// [`Self::check_profile1_rewards`].
    fn check_profile1_block(
        &self,
        header: &Header,
        body: &<N42Block as reth_primitives_traits::Block>::Body,
    ) -> Result<(), ConsensusError> {
        self.check_profile1_slot(header)?;
        self.check_profile1_rewards(header, body)
    }

    /// Profile 1 (B6, A8): a block's withdrawals are exactly the rewards this
    /// node computes for it, `devBlockReward` to its coinbase and to the
    /// faucet (`gov5_dev_reward_withdrawals`): same recipients, amounts,
    /// count, order and index fields. The header and payload bindings only
    /// tie the body to whatever the leader committed; gov5 refuses a block
    /// whose rewards are not its own (`checkProfile1Rewards`), so this does
    /// too. Other chains are not checked.
    fn check_profile1_rewards(
        &self,
        header: &Header,
        body: &<N42Block as reth_primitives_traits::Block>::Body,
    ) -> Result<(), ConsensusError> {
        if !self.is_profile1_chain() {
            return Ok(());
        }
        crate::gov5_rewards::check_profile1_reward_withdrawals(
            self.chain_spec.genesis(),
            header.beneficiary,
            body.withdrawals.as_deref().map(Vec::as_slice),
        )
        .map_err(|reason| {
            ConsensusError::other(std::io::Error::other(format!(
                "profile 1 (B6): block {} withdrawals are not this node's rewards: {reason}",
                header.number
            )))
        })
    }

    /// Create a new N42 consensus adapter (without validator set).
    /// QC verification is skipped until `set_validator_set` is called.
    pub fn new(chain_spec: Arc<C>) -> Self {
        Self {
            inner: EthBeaconConsensus::new(chain_spec.clone()),
            chain_spec,
            validator_set: Arc::new(ArcSwapOption::empty()),
            validator_set_resolver: None,
            header_profile: N42HeaderProfile::Ethereum,
            committee_pool: None,
            profile1_header_gate: None,
        }
    }

    /// Create a new N42 consensus adapter with a validator set for QC verification.
    pub fn with_validator_set(chain_spec: Arc<C>, validator_set: ValidatorSet) -> Self {
        Self::with_validator_set_store(
            chain_spec,
            Arc::new(ArcSwapOption::from_pointee(validator_set)),
        )
    }

    /// Create a new N42 consensus adapter backed by a shared validator-set store.
    pub fn with_validator_set_store(
        chain_spec: Arc<C>,
        validator_set: Arc<ArcSwapOption<ValidatorSet>>,
    ) -> Self {
        Self::with_validator_set_store_and_resolver(chain_spec, validator_set, None)
    }

    /// Create a new N42 consensus adapter backed by a shared validator-set store and
    /// an optional epoch-aware resolver.
    pub fn with_validator_set_store_and_resolver(
        chain_spec: Arc<C>,
        validator_set: Arc<ArcSwapOption<ValidatorSet>>,
        validator_set_resolver: Option<ValidatorSetResolver>,
    ) -> Self {
        Self {
            inner: EthBeaconConsensus::new(chain_spec.clone()),
            chain_spec,
            validator_set,
            validator_set_resolver,
            header_profile: N42HeaderProfile::Ethereum,
            committee_pool: None,
            profile1_header_gate: None,
        }
    }

    /// Selects non-standard header semantics for an explicitly identified N42 chain.
    pub const fn with_header_profile(mut self, header_profile: N42HeaderProfile) -> Self {
        self.header_profile = header_profile;
        self
    }

    /// Enforces gov5's committee-evidence link (`parentBeaconRoot ==
    /// Blake3(parent evidence)`) on every header validated under the Gov5
    /// profile. Inert under the Ethereum profile.
    pub fn with_committee_pool(mut self, pool: Arc<SimulatedCommitteePool>) -> Self {
        self.committee_pool = Some(pool);
        self
    }

    /// Installs the Profile-1 header gate ([`Profile1HeaderCheck`]). Inert
    /// on a chain that is not a Profile-1 chain.
    pub fn with_profile1_header_gate(mut self, gate: Arc<dyn Profile1HeaderCheck>) -> Self {
        self.profile1_header_gate = Some(gate);
        self
    }

    /// The committee pool the link check uses, when one is configured.
    pub fn committee_pool(&self) -> Option<&Arc<SimulatedCommitteePool>> {
        self.committee_pool.as_ref()
    }

    /// Sets or updates the validator set.
    pub fn set_validator_set(&mut self, validator_set: ValidatorSet) {
        self.validator_set.store(Some(Arc::new(validator_set)));
    }

    #[cfg(test)]
    fn validator_set_for_view(&self, view: u64) -> Option<Arc<ValidatorSet>> {
        self.validator_set_resolver
            .as_ref()
            .and_then(|resolver| resolver(view))
            .or_else(|| self.validator_set.load_full())
    }
}

impl<C> FullConsensus<N42Primitives> for N42Consensus<C>
where
    C: EthChainSpec<Header = Header> + EthereumHardforks + Debug + Send + Sync,
{
    fn validate_block_post_execution(
        &self,
        block: &RecoveredBlock<N42Block>,
        result: &BlockExecutionResult<
            <N42Primitives as reth_primitives_traits::NodePrimitives>::Receipt,
        >,
        receipt_root_bloom: Option<reth_consensus::ReceiptRootBloom>,
        block_access_list_hash: Option<B256>,
    ) -> Result<(), ConsensusError> {
        if self.header_profile == N42HeaderProfile::Gov5H2 && self.is_profile1_chain() {
            // Profile 1 (A10/AM25): header N carries N−1's result, so N's own
            // receipts root, bloom, gas and requests hash are not in N's
            // header. They are compared with what N's child carries: the
            // QMDB state-root job checks N's five carried fields against this
            // node's result for N−1 and files N's own. Here the copy the
            // inner rules read gets N's own values, which makes only their
            // self-comparison of the deferred fields a tautology; everything
            // else they check still applies.
            let logs_bloom = receipt_root_bloom.map_or_else(
                || {
                    result.receipts.iter().fold(Bloom::ZERO, |bloom, receipt| {
                        bloom | receipt.with_bloom_ref().bloom_ref()
                    })
                },
                |(_, bloom)| bloom,
            );
            let receipts_root = gov5_native_receipts_root(&result.receipts);
            let mut header = block.header().clone();
            header.receipts_root = receipts_root;
            header.logs_bloom = logs_bloom;
            header.gas_used = result.gas_used;
            header.requests_hash = Some(result.requests.requests_hash());
            let header_only = RecoveredBlock::new_unhashed(
                N42Block {
                    header,
                    body: Default::default(),
                },
                Vec::new(),
            );
            return <EthBeaconConsensus<C> as FullConsensus<N42Primitives>>::validate_block_post_execution(
                &self.inner,
                &header_only,
                result,
                Some((receipts_root, logs_bloom)),
                block_access_list_hash,
            );
        }
        if self.header_profile == N42HeaderProfile::Gov5H2 {
            let native_root = gov5_native_receipts_root(&result.receipts);
            if native_root != block.header().receipts_root {
                return Err(ConsensusError::BodyReceiptRootDiff(
                    reth_primitives_traits::GotExpected {
                        got: native_root,
                        expected: block.header().receipts_root,
                    }
                    .into(),
                ));
            }

            // The remaining checks (gas used, logs bloom, requests hash, access
            // list hash) read only the header. The header of this profile
            // commits to the native receipts root checked above, so the
            // Ethereum receipt trie is not built: the inner comparison gets
            // the header's own value, and the bloom is the one real input.
            let logs_bloom = receipt_root_bloom.map_or_else(
                || {
                    result.receipts.iter().fold(Bloom::ZERO, |bloom, receipt| {
                        bloom | receipt.with_bloom_ref().bloom_ref()
                    })
                },
                |(_, bloom)| bloom,
            );
            let header = block.header().clone();
            let receipts_root = header.receipts_root;
            let header_only = RecoveredBlock::new_unhashed(
                N42Block {
                    header,
                    body: Default::default(),
                },
                Vec::new(),
            );
            return <EthBeaconConsensus<C> as FullConsensus<N42Primitives>>::validate_block_post_execution(
                &self.inner,
                &header_only,
                result,
                Some((receipts_root, logs_bloom)),
                block_access_list_hash,
            );
        }
        <EthBeaconConsensus<C> as FullConsensus<N42Primitives>>::validate_block_post_execution(
            &self.inner,
            block,
            result,
            receipt_root_bloom,
            block_access_list_hash,
        )
    }

    fn uses_receipt_root(&self) -> bool {
        self.header_profile != N42HeaderProfile::Gov5H2
    }
}

impl<C> Consensus<N42Block> for N42Consensus<C>
where
    C: EthChainSpec<Header = Header> + EthereumHardforks + Debug + Send + Sync,
{
    fn validate_body_against_header(
        &self,
        body: &<N42Block as reth_primitives_traits::Block>::Body,
        header: &SealedHeader<Header>,
    ) -> Result<(), ConsensusError> {
        self.check_profile1_block(header.header(), body)?;
        if self.header_profile == N42HeaderProfile::Gov5H2 {
            let mut normalized = self
                .normalize_header(header.header())
                .map_err(ConsensusError::other)?;
            let mut normalized_body = body.clone();
            if validate_gov5_replay_v2_header(header.header()).is_ok() {
                normalized_body.withdrawals = None;
            } else {
                normalize_gov5_rewards(&mut normalized, &normalized_body)
                    .map_err(ConsensusError::other)?;
            }
            return <EthBeaconConsensus<C> as Consensus<N42Block>>::validate_body_against_header(
                &self.inner,
                &normalized_body,
                &SealedHeader::seal_slow(normalized),
            );
        }
        <EthBeaconConsensus<C> as Consensus<N42Block>>::validate_body_against_header(
            &self.inner,
            body,
            header,
        )
    }

    /// Profile 1: an unbound header (see [`Profile1GateRefusal::Unbound`])
    /// is retryable, so reth does not cache the block as invalid. Every
    /// other refusal stays permanent.
    fn is_transient_error(&self, error: &ConsensusError) -> bool {
        error
            .as_other()
            .and_then(|other| other.downcast_ref::<Profile1HeaderGateError>())
            .is_some_and(Profile1HeaderGateError::is_transient)
    }

    fn validate_block_pre_execution(
        &self,
        block: &SealedBlock<N42Block>,
    ) -> Result<(), ConsensusError> {
        self.validate_block_pre_execution_with_tx_root(block, None)
    }

    fn validate_block_pre_execution_with_tx_root(
        &self,
        block: &SealedBlock<N42Block>,
        transaction_root: Option<B256>,
    ) -> Result<(), ConsensusError> {
        // The 0x05 transactions this block may still hold. A block with one
        // more is invalid on every chain; a genesis that doesn't read refused
        // the start.
        let genesis = self.chain_spec.genesis();
        let mut pq_left = n42_chainspec::native::pq_tx_limit(
            n42_chainspec::native::pq_tx_block(genesis).ok().flatten(),
            block.number,
            block.gas_limit,
        );
        let profile1 = n42_chainspec::profile1::genesis_declares_profile(genesis);
        for transaction in &block.body().transactions {
            let ty = alloy_eips::Typed2718::ty(transaction);
            let checked = if ty == n42_tx_types::FALCON_TX_TYPE_ID {
                pq_left
                    .checked_sub(1)
                    .map(|left| pq_left = left)
                    .ok_or_else(|| {
                        "transaction type 0x05: not valid yet, or more than the block may hold"
                            .to_owned()
                    })
            } else if profile1 {
                // C1-C4: of the other types Profile 1 admits 0x00, 0x01, 0x02
                // and 0x04 only.
                n42_chainspec::profile1::check_profile1_tx_type(ty)
            } else {
                Ok(())
            };
            checked.map_err(|reason| ConsensusError::other(std::io::Error::other(reason)))?;
        }
        self.check_profile1_block(block.header(), block.body())?;
        if self.header_profile != N42HeaderProfile::Gov5H2 {
            return self
                .inner
                .validate_block_pre_execution_with_tx_root(block, transaction_root);
        }
        let mut header = self
            .normalize_header(block.header())
            .map_err(ConsensusError::other)?;
        let body = block.body();
        // Normalization leaves the transactions alone, so the root of this
        // body is the root of the normalized block.
        let transaction_root = transaction_root
            .unwrap_or_else(|| reth_primitives_traits::BlockBody::calculate_tx_root(body));
        // Besides the root, the inner check reads the transactions only for
        // the blob gas sum and, from Osaka on, the block size. A block with
        // neither is checked on a copy without its transactions.
        //
        // AM2: on Profile 1 `hotstuff.maxBlockBytes` is the only size bound;
        // the inner 8 MiB check never sees the transactions. B15 measures the
        // block's gov5 wire encoding, as the vote does
        // (`profile1_block_wire_length_of`), never reth's normalised block.
        let profile1_max_block_bytes =
            n42_chainspec::profile1::profile1_config().map(|config| config.max_block_bytes);
        if let Some(max) = profile1_max_block_bytes
            && let Some(limit) =
                n42_chainspec::profile1::block_rlp_size_limit(Some(max), true, usize::MAX)
        {
            let wire_length = crate::profile1_wire::profile1_sealed_block_wire_length(block);
            if wire_length > limit {
                return Err(ConsensusError::BlockTooLarge {
                    rlp_length: wire_length,
                    max_rlp_length: limit,
                });
            }
        }
        let needs_transactions = (profile1_max_block_bytes.is_none()
            && self
                .chain_spec
                .is_osaka_active_at_timestamp(header.timestamp))
            || body
                .transactions
                .iter()
                .any(|transaction| transaction.blob_gas_used().is_some());
        let mut normalized_body = if needs_transactions {
            body.clone()
        } else {
            alloy_consensus::BlockBody {
                transactions: Vec::new(),
                ommers: body.ommers.clone(),
                withdrawals: body.withdrawals.clone(),
            }
        };
        if validate_gov5_replay_v2_header(block.header()).is_ok() {
            normalized_body.withdrawals = None;
        } else {
            normalize_gov5_rewards(&mut header, &normalized_body).map_err(ConsensusError::other)?;
        }
        let normalized = N42Block {
            header,
            body: normalized_body,
        };
        self.inner.validate_block_pre_execution_with_tx_root(
            &normalized.seal_slow(),
            Some(transaction_root),
        )
    }
}

impl<C> HeaderValidator<Header> for N42Consensus<C>
where
    C: EthChainSpec<Header = Header> + EthereumHardforks + Debug + Send + Sync,
{
    fn validate_header(&self, header: &SealedHeader<Header>) -> Result<(), ConsensusError> {
        self.check_profile1_slot(header.header())?;
        if self.header_profile == N42HeaderProfile::Gov5H2 {
            let normalized = self
                .normalize_header(header.header())
                .map_err(ConsensusError::other)?;
            return self
                .inner
                .validate_header(&SealedHeader::seal_slow(normalized));
        }
        self.inner.validate_header(header)
    }

    fn validate_header_against_parent(
        &self,
        header: &SealedHeader<Header>,
        parent: &SealedHeader<Header>,
    ) -> Result<(), ConsensusError> {
        self.check_profile1_slot(header.header())?;
        self.check_profile1_header(header, parent)?;
        if self.header_profile == N42HeaderProfile::Gov5H2 {
            if parent.hash() != header.parent_hash {
                return Err(ConsensusError::ParentHashMismatch(
                    reth_primitives_traits::GotExpected {
                        got: header.parent_hash,
                        expected: parent.hash(),
                    }
                    .into(),
                ));
            }
            if parent.number.checked_add(1) != Some(header.number) {
                return Err(ConsensusError::ParentBlockNumberMismatch {
                    parent_block_number: parent.number,
                    block_number: header.number,
                });
            }
            // gov5's committee-evidence link (`hotstuff/adapter.go VerifyHeader`):
            // the child's parentBeaconRoot must be Blake3 of the parent's simulated
            // committee evidence, rebuilt from the parent actually being extended
            // (its number, gov5 hash and native receipts root), never from a
            // by-number store. Genesis has no evidence; its child carries zero.
            if let Some(pool) = &self.committee_pool {
                pool.verify_parent_link(
                    header.number,
                    header.parent_beacon_block_root,
                    parent.number,
                    &parent.hash(),
                    &parent.receipts_root,
                )
                .map_err(|error| {
                    metrics::counter!("n42_gov5_committee_evidence_link_broken_total").increment(1);
                    tracing::error!(
                        target: "n42::consensus",
                        number = header.number,
                        block_hash = %header.hash(),
                        parent_hash = %parent.hash(),
                        %error,
                        "REJECTING gov5 header: committee-evidence link broken"
                    );
                    ConsensusError::other(error)
                })?;
            }
            let profile1 = self.is_profile1_chain();
            let mut header = self
                .normalize_header(header.header())
                .map_err(ConsensusError::other)?;
            let parent = if parent.number == 0 {
                parent.header().clone()
            } else {
                self.normalize_header(parent.header())
                    .map_err(ConsensusError::other)?
            };
            // Profile 1 (B4) admits a child with its parent's timestamp;
            // reth's rule is strictly later. The equal case is checked here
            // and the temporary copy is moved one second on: nothing else the
            // inner rules read (gas limit, base fee, blob parameters of the
            // same fork) depends on the timestamp.
            if profile1 {
                if header.timestamp < parent.timestamp {
                    return Err(ConsensusError::TimestampIsInPast {
                        parent_timestamp: parent.timestamp,
                        timestamp: header.timestamp,
                    });
                }
                if header.timestamp == parent.timestamp {
                    header.timestamp += 1;
                }
            }
            // The inner Ethereum validator must compare like-for-like normalized headers. The
            // authenticated outer parent link was checked above; rewriting only this temporary
            // copy avoids comparing the Gov5 hash to its Ethereum-normalized hash.
            header.parent_hash = parent.hash_slow();
            return self.inner.validate_header_against_parent(
                &SealedHeader::seal_slow(header),
                &SealedHeader::seal_slow(parent),
            );
        }
        self.inner.validate_header_against_parent(header, parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{BlockBody, EthereumReceipt, TxType};
    use alloy_primitives::{Address, B256};
    use bitvec::prelude::*;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::{BlsSecretKey, bls::AggregateSignature, consensus::QuorumCertificate};

    use crate::extra_data::{encode_qc_to_extra_data, extract_qc_from_extra_data};
    use crate::protocol::quorum::{
        commit_signing_message, signing_message, verify_commit_qc, verify_qc,
    };
    use crate::validator::ValidatorSet;

    fn test_key(seed: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[seed; 32]).expect("deterministic test key should be valid")
    }

    /// Helper: create a test validator set of size `n` along with the secret keys.
    fn test_validator_set(n: usize) -> (Vec<BlsSecretKey>, ValidatorSet) {
        let sks: Vec<_> = (0..n).map(|i| test_key(0x60 + i as u8)).collect();
        let infos: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let f = ((n as u32).saturating_sub(1)) / 3;
        let vs = ValidatorSet::new(&infos, f);
        (sks, vs)
    }

    #[test]
    fn test_new_without_validator_set() {
        let chain_spec = n42_chainspec::n42_dev_chainspec();
        let consensus = N42Consensus::new(chain_spec);
        assert!(consensus.validator_set.load_full().is_none());
    }

    #[test]
    fn gov5_header_profile_accepts_only_zero_empty_ommers_semantics() {
        let chain_spec = n42_chainspec::n42_dev_chainspec();
        let standard = N42Consensus::new(chain_spec.clone());
        let gov5 = N42Consensus::new(chain_spec).with_header_profile(N42HeaderProfile::Gov5H2);
        let body = BlockBody::<n42_tx_types::N42TxEnvelope>::default();
        let valid_extra = [b"N42H".as_slice(), &[0_u8; 8]].concat();
        let header = SealedHeader::seal_slow(Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::ZERO,
            extra_data: valid_extra.clone().into(),
            ..Default::default()
        });

        assert!(
            standard
                .validate_body_against_header(&body, &header)
                .is_err()
        );
        gov5.validate_body_against_header(&body, &header).unwrap();

        let bad_tx_root = SealedHeader::seal_slow(Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::ZERO,
            extra_data: valid_extra.into(),
            transactions_root: B256::ZERO,
            ..Default::default()
        });
        assert!(
            gov5.validate_body_against_header(&body, &bad_tx_root)
                .is_err()
        );
    }

    #[test]
    fn gov5_header_profile_bounds_and_identifies_h2_extra_data() {
        let chain_spec = reth_chainspec::MAINNET.clone();
        let standard = N42Consensus::new(chain_spec.clone());
        let gov5 = N42Consensus::new(chain_spec).with_header_profile(N42HeaderProfile::Gov5H2);
        let valid_extra = [b"N42H".as_slice(), &[0_u8; 8], &[0_u8; 96]].concat();
        let header = SealedHeader::seal_slow(Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::ZERO,
            extra_data: valid_extra.clone().into(),
            base_fee_per_gas: Some(0),
            ..Default::default()
        });

        assert!(standard.validate_header(&header).is_err());
        gov5.validate_header(&header).unwrap();

        let malformed = SealedHeader::seal_slow(Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::ZERO,
            extra_data: [b"BAD!".as_slice(), &[0_u8; 8]].concat().into(),
            base_fee_per_gas: Some(0),
            ..Default::default()
        });
        assert!(gov5.validate_header(&malformed).is_err());
        let legacy = SealedHeader::seal_slow(Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::from(1),
            extra_data: [b"N42H".as_slice(), &[0_u8; 8]].concat().into(),
            base_fee_per_gas: Some(0),
            ..Default::default()
        });
        gov5.validate_header(&legacy).unwrap();
        let invalid_difficulty = Header {
            difficulty: U256::from(2),
            ..legacy.header().clone()
        };
        assert_eq!(
            validate_gov5_h2_header(&invalid_difficulty),
            Err(N42HeaderProfileError::Gov5Difficulty(U256::from(2)))
        );
        assert_eq!(
            validate_gov5_header_extra(&[0_u8; 11]),
            Err(N42HeaderProfileError::Gov5ExtraTooShort(11))
        );
        assert_eq!(
            validate_gov5_header_extra(&vec![0_u8; MAX_GOV5_HEADER_EXTRA_BYTES + 1]),
            Err(N42HeaderProfileError::Gov5ExtraTooLong(
                MAX_GOV5_HEADER_EXTRA_BYTES + 1
            ))
        );
    }

    #[test]
    fn gov5_replay_parent_validation_preserves_authenticated_outer_link() {
        let gov5 = N42Consensus::new(Arc::new(ChainSpec::<Header>::default()))
            .with_header_profile(N42HeaderProfile::Gov5H2);
        let replay_header = |number, parent_hash, timestamp| Header {
            parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            difficulty: U256::ZERO,
            number,
            gas_limit: 30_000_000,
            timestamp,
            extra_data: Bytes::from(vec![0_u8; 32]),
            base_fee_per_gas: Some(0),
            withdrawals_root: Some(keccak256([])),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
            ..Default::default()
        };
        let parent = SealedHeader::seal_slow(replay_header(1, B256::repeat_byte(0x11), 4));
        let child = SealedHeader::seal_slow(replay_header(2, parent.hash(), 8));

        gov5.validate_header_against_parent(&child, &parent)
            .unwrap();

        let forged = SealedHeader::seal_slow(Header {
            parent_hash: B256::repeat_byte(0x42),
            ..child.header().clone()
        });
        assert!(matches!(
            gov5.validate_header_against_parent(&forged, &parent),
            Err(ConsensusError::ParentHashMismatch(_))
        ));
    }

    /// A live gov5 header under Prague carries the requests hash, as on
    /// Ethereum: one without it is refused, and post-execution checks the
    /// hash against the requests execution produced.
    #[test]
    fn gov5_prague_header_is_held_to_the_requests_hash() {
        let chain_spec = reth_chainspec::MAINNET.clone();
        // Mainnet's Prague timestamp, which is also gov5's `pectraTime`.
        let prague = 1_746_612_311_u64;
        assert!(chain_spec.is_prague_active_at_timestamp(prague));
        assert!(!chain_spec.is_prague_active_at_timestamp(prague - 1));
        let gov5 = N42Consensus::new(chain_spec).with_header_profile(N42HeaderProfile::Gov5H2);
        let valid_extra = [b"N42H".as_slice(), &[0_u8; 8], &[0_u8; 96]].concat();
        let mut header = Header {
            ommers_hash: B256::ZERO,
            difficulty: U256::ZERO,
            extra_data: valid_extra.into(),
            base_fee_per_gas: Some(0),
            timestamp: prague + 12,
            number: 13_560_376,
            gas_limit: 30_000_000,
            withdrawals_root: Some(keccak256([])),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
            ..Default::default()
        };
        gov5.validate_header(&SealedHeader::seal_slow(header.clone()))
            .unwrap();
        // Nothing is filled in for a header that lacks the field.
        let without = Header { requests_hash: None, ..header.clone() };
        assert_eq!(gov5.normalize_header(&without).unwrap().requests_hash, None);
        assert!(matches!(
            gov5.validate_header(&SealedHeader::seal_slow(without)),
            Err(ConsensusError::RequestsHashMissing)
        ));
        // Before Prague it is the other way round.
        header.timestamp = prague - 1;
        assert!(matches!(
            gov5.validate_header(&SealedHeader::seal_slow(header.clone())),
            Err(ConsensusError::RequestsHashUnexpected)
        ));

        // Post-execution: an empty request list matches; a produced request does not.
        let receipt = EthereumReceipt {
            tx_type: n42_tx_types::N42TxType::Eth(TxType::Legacy),
            success: true,
            cumulative_gas_used: 21_000,
            logs: Vec::new(),
        };
        let native_root = gov5_native_receipts_root(std::slice::from_ref(&receipt));
        header.timestamp = prague + 12;
        header.receipts_root = native_root;
        header.gas_used = 21_000;
        let block = RecoveredBlock::new_unhashed(
            N42Block {
                header,
                body: Default::default(),
            },
            Vec::new(),
        );
        let result = BlockExecutionResult {
            receipts: vec![receipt],
            gas_used: 21_000,
            ..Default::default()
        };
        gov5.validate_block_post_execution(&block, &result, None, None)
            .unwrap();
        let with_request = BlockExecutionResult {
            requests: alloy_eips::eip7685::Requests::new(vec![alloy_primitives::Bytes::from(
                vec![1u8; 20],
            )]),
            ..result
        };
        assert!(matches!(
            gov5.validate_block_post_execution(&block, &with_request, None, None),
            Err(ConsensusError::BodyRequestsHashDiff(_))
        ));
    }

    #[test]
    fn gov5_post_execution_uses_native_receipt_commitment() {
        let chain_spec = reth_chainspec::MAINNET.clone();
        let standard = N42Consensus::new(chain_spec.clone());
        let gov5 = N42Consensus::new(chain_spec).with_header_profile(N42HeaderProfile::Gov5H2);
        let receipt = EthereumReceipt {
            tx_type: n42_tx_types::N42TxType::Eth(TxType::Legacy),
            success: true,
            cumulative_gas_used: 21_000,
            logs: Vec::new(),
        };
        let native_root = gov5_native_receipts_root(std::slice::from_ref(&receipt));
        let block = RecoveredBlock::new_unhashed(
            N42Block {
                header: Header {
                    number: 13_000_000,
                    gas_used: 21_000,
                    receipts_root: native_root,
                    ..Default::default()
                },
                body: Default::default(),
            },
            Vec::new(),
        );
        let result = BlockExecutionResult {
            receipts: vec![receipt],
            gas_used: 21_000,
            ..Default::default()
        };

        assert!(
            standard
                .validate_block_post_execution(&block, &result, None, None)
                .is_err()
        );
        gov5.validate_block_post_execution(&block, &result, None, None)
            .unwrap();

        let mut forged = block.into_block();
        forged.header.receipts_root = B256::repeat_byte(0x42);
        let forged = RecoveredBlock::new_unhashed(forged, Vec::new());
        assert!(matches!(
            gov5.validate_block_post_execution(&forged, &result, None, None),
            Err(ConsensusError::BodyReceiptRootDiff(_))
        ));
    }

    /// The Gov5 profile builds no receipt trie: the logs bloom and the gas
    /// used are still compared with the header.
    #[test]
    fn gov5_post_execution_checks_bloom_and_gas_without_a_receipt_trie() {
        let chain_spec = reth_chainspec::MAINNET.clone();
        let standard = N42Consensus::new(chain_spec.clone());
        let gov5 = N42Consensus::new(chain_spec).with_header_profile(N42HeaderProfile::Gov5H2);
        assert!(standard.uses_receipt_root());
        assert!(!gov5.uses_receipt_root());

        let log = alloy_primitives::Log::new_unchecked(
            alloy_primitives::Address::repeat_byte(0x11),
            vec![B256::repeat_byte(0x22)],
            Bytes::new(),
        );
        let receipt = EthereumReceipt {
            tx_type: n42_tx_types::N42TxType::Eth(TxType::Legacy),
            success: true,
            cumulative_gas_used: 30_000,
            logs: vec![log],
        };
        let logs_bloom = *receipt.with_bloom_ref().bloom_ref();
        assert_ne!(logs_bloom, Bloom::ZERO);
        let header = Header {
            number: 13_500_000,
            gas_used: 30_000,
            receipts_root: gov5_native_receipts_root(std::slice::from_ref(&receipt)),
            logs_bloom,
            ..Default::default()
        };
        let block_with = |header: Header| {
            RecoveredBlock::new_unhashed(
                N42Block {
                    header,
                    body: Default::default(),
                },
                Vec::new(),
            )
        };
        let result = BlockExecutionResult {
            receipts: vec![receipt],
            gas_used: 30_000,
            ..Default::default()
        };

        gov5.validate_block_post_execution(&block_with(header.clone()), &result, None, None)
            .unwrap();
        assert!(matches!(
            gov5.validate_block_post_execution(
                &block_with(Header {
                    logs_bloom: Bloom::ZERO,
                    ..header.clone()
                }),
                &result,
                None,
                None
            ),
            Err(ConsensusError::BodyBloomLogDiff(_))
        ));
        assert!(matches!(
            gov5.validate_block_post_execution(
                &block_with(Header {
                    gas_used: 29_999,
                    ..header
                }),
                &result,
                None,
                None
            ),
            Err(ConsensusError::BlockGasUsed { .. })
        ));
    }

    /// The shared vector of amendment 6: a block holds one 0x05 transaction
    /// for every 80,000 gas of its limit, from the height the genesis names.
    #[test]
    fn a_block_holds_0x05_transactions_from_its_height_up_to_the_number() {
        use alloy_eips::Decodable2718;
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/falcon512_block_limit.json")).unwrap();
        let refused = |pq_tx_block: Option<u64>, number: u64, case: &serde_json::Value| {
            let mut spec = (*reth_chainspec::MAINNET).as_ref().clone();
            if let Some(first) = pq_tx_block {
                let key = n42_chainspec::native::PQ_TX_BLOCK_KEY.to_owned();
                spec.genesis.config.extra_fields.insert(key, first.into());
            }
            let transactions = case["transactions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|raw| {
                    let raw = alloy_primitives::hex::decode(raw.as_str().unwrap()).unwrap();
                    n42_tx_types::N42TxEnvelope::decode_2718_exact(&raw).unwrap()
                })
                .collect();
            let block = N42Block {
                header: Header {
                    number,
                    gas_limit: case["gasLimit"].as_u64().unwrap(),
                    ..Default::default()
                },
                body: alloy_consensus::BlockBody {
                    transactions,
                    ..Default::default()
                },
            }
            .seal_slow();
            // The bare block fails later rules; only this one names the type.
            N42Consensus::new(Arc::new(spec))
                .validate_block_pre_execution(&block)
                .unwrap_err()
                .to_string()
                .contains("0x05")
        };
        let cases = vector["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        for case in cases {
            let valid = case["valid"].as_bool().unwrap();
            assert_eq!(refused(Some(50), 50, case), !valid, "{}", case["name"]);
            assert_eq!(refused(Some(0), 1, case), !valid, "{}", case["name"]);
            assert!(refused(Some(50), 49, case), "before its height");
            assert!(refused(None, 50, case), "without the key");
        }
    }

    /// The pre-execution check takes a supplied transactions root, derives it
    /// from the real body when none is supplied, and compares either with the
    /// header, although the inner rules run on a copy without transactions.
    #[test]
    fn gov5_pre_execution_binds_the_transactions_root_to_the_header() {
        use alloy_consensus::{SignableTransaction, TxLegacy, proofs::calculate_transaction_root};

        let gov5 = N42Consensus::new(reth_chainspec::MAINNET.clone())
            .with_header_profile(N42HeaderProfile::Gov5H2);
        let signed = TxLegacy {
            gas_limit: 21_000,
            ..Default::default()
        }
        .into_signed(alloy_primitives::Signature::new(
            U256::from(1),
            U256::from(2),
            false,
        ));
        let transactions = vec![n42_tx_types::N42TxEnvelope::from(
            alloy_consensus::EthereumTxEnvelope::<alloy_consensus::TxEip4844>::Legacy(signed),
        )];
        let root = calculate_transaction_root(&transactions);
        assert_ne!(root, EMPTY_ROOT_HASH);
        let valid_extra = [b"N42H".as_slice(), &[0_u8; 8], &[0_u8; 96]].concat();
        let block_with = |transactions_root: B256| {
            N42Block {
                header: Header {
                    ommers_hash: B256::ZERO,
                    difficulty: U256::ZERO,
                    extra_data: valid_extra.clone().into(),
                    number: 13_500_000,
                    transactions_root,
                    ..Default::default()
                },
                body: alloy_consensus::BlockBody {
                    transactions: transactions.clone(),
                    ommers: Vec::new(),
                    withdrawals: None,
                },
            }
            .seal_slow()
        };

        let block = block_with(root);
        gov5.validate_block_pre_execution(&block).unwrap();
        gov5.validate_block_pre_execution_with_tx_root(&block, Some(root))
            .unwrap();
        assert!(matches!(
            gov5.validate_block_pre_execution_with_tx_root(&block, Some(EMPTY_ROOT_HASH)),
            Err(ConsensusError::BodyTransactionRootDiff(_))
        ));
        // The header claims the root of an empty body; the real body decides.
        assert!(matches!(
            gov5.validate_block_pre_execution(&block_with(EMPTY_ROOT_HASH)),
            Err(ConsensusError::BodyTransactionRootDiff(_))
        ));
    }

    #[test]
    fn test_with_validator_set() {
        let chain_spec = n42_chainspec::n42_dev_chainspec();
        let (_, vs) = test_validator_set(4);
        let consensus = N42Consensus::with_validator_set(chain_spec, vs);
        let loaded = consensus.validator_set.load_full();
        assert!(loaded.is_some());
        let vs_ref = loaded.as_ref().unwrap();
        assert_eq!(vs_ref.len(), 4);
        assert_eq!(vs_ref.quorum_size(), 3);
    }

    #[test]
    fn test_set_validator_set() {
        let chain_spec = n42_chainspec::n42_dev_chainspec();
        let mut consensus = N42Consensus::new(chain_spec);
        assert!(consensus.validator_set.load_full().is_none());

        let (_, vs) = test_validator_set(7);
        consensus.set_validator_set(vs);
        let loaded = consensus.validator_set.load_full();
        assert!(loaded.is_some());
        assert_eq!(loaded.as_ref().unwrap().len(), 7);
    }

    #[test]
    fn test_validator_set_resolver_overrides_current_set_for_matching_view() {
        let chain_spec = n42_chainspec::n42_dev_chainspec();
        let (_, current_vs) = test_validator_set(4);
        let (_, resolved_vs) = test_validator_set(7);
        let expected_resolved_len = resolved_vs.len();
        let expected_current_len = current_vs.len();
        let resolver_vs = resolved_vs.clone();
        let resolver: ValidatorSetResolver = Arc::new(move |view| {
            if view == 42 {
                Some(Arc::new(resolver_vs.clone()))
            } else {
                None
            }
        });

        let consensus = N42Consensus::with_validator_set_store_and_resolver(
            chain_spec,
            Arc::new(ArcSwapOption::from_pointee(current_vs)),
            Some(resolver),
        );

        let resolved = consensus.validator_set_for_view(42).unwrap();
        assert_eq!(resolved.len(), expected_resolved_len);

        let fallback = consensus.validator_set_for_view(1).unwrap();
        assert_eq!(fallback.len(), expected_current_len);
    }

    /// End-to-end test of the QC verification path used by adapter:
    /// encode QC → extract from extra_data → verify_qc
    #[test]
    fn test_qc_extraction_and_verification_path() {
        let (sks, vs) = test_validator_set(4);
        let view = 42u64;
        let block_hash = B256::repeat_byte(0xCC);

        let msg = signing_message(view, &block_hash);
        let sigs: Vec<_> = sks[0..3].iter().map(|sk| sk.sign(&msg)).collect();
        let sig_refs: Vec<_> = sigs.iter().collect();
        let agg = AggregateSignature::aggregate(&sig_refs).unwrap();
        let mut signers = bitvec![u8, Msb0; 0; 4];
        signers.set(0, true);
        signers.set(1, true);
        signers.set(2, true);

        let qc = QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: agg,
            signers,
        };

        let extra_data = encode_qc_to_extra_data(&qc).unwrap();
        let extracted = extract_qc_from_extra_data(&extra_data)
            .expect("extraction should succeed")
            .expect("should contain a QC");

        let result = verify_qc(&extracted, &vs);
        assert!(result.is_ok());
    }

    /// End-to-end test of the CommitQC verification fallback path.
    /// adapter tries verify_qc first, then falls back to verify_commit_qc.
    #[test]
    fn test_commit_qc_verification_fallback_path() {
        let (sks, vs) = test_validator_set(4);
        let view = 99u64;
        let block_hash = B256::repeat_byte(0xDD);
        let changes_hash = B256::ZERO;

        let msg = commit_signing_message(view, &block_hash, &changes_hash);
        let sigs: Vec<_> = sks[0..3].iter().map(|sk| sk.sign(&msg)).collect();
        let sig_refs: Vec<_> = sigs.iter().collect();
        let agg = AggregateSignature::aggregate(&sig_refs).unwrap();
        let mut signers = bitvec![u8, Msb0; 0; 4];
        signers.set(0, true);
        signers.set(1, true);
        signers.set(2, true);

        let qc = QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: agg,
            signers,
        };

        let extra_data = encode_qc_to_extra_data(&qc).unwrap();
        let extracted = extract_qc_from_extra_data(&extra_data).unwrap().unwrap();

        assert!(verify_qc(&extracted, &vs).is_err());

        let fallback_result = verify_qc(&extracted, &vs)
            .or_else(|_| verify_commit_qc(&extracted, &vs, &changes_hash));
        assert!(fallback_result.is_ok());
    }

    #[test]
    fn test_no_qc_in_extra_data_is_acceptable() {
        use alloy_primitives::Bytes;

        let result = extract_qc_from_extra_data(&Bytes::new());
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());

        let result = extract_qc_from_extra_data(&Bytes::from_static(b"some other data"));
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    /// `refusedConfigs` of gov5's reward vectors: each `change`, made to the
    /// genesis that loads, is refused by the Profile-1 genesis loader for that
    /// change.
    #[test]
    fn gov5_p1_reward_vectors_refused_configs() {
        use serde_json::{Value, json};
        let file: Value = serde_json::from_slice(include_bytes!(
            "../testdata/profile1/gov5/rewards/p1_reward_vectors.json"
        ))
        .unwrap();
        let base: Value = serde_json::from_str(include_str!(
            "../../n42-chainspec/testdata/profile1/V1/genesis_8s.json"
        ))
        .unwrap();
        n42_chainspec::profile1::profile1_chain_spec(&base).unwrap();
        // (name, the file's change, the JSON pointer of the changed object,
        // the key, its new value or none, what the refusal says)
        type Change = (
            &'static str,
            &'static str,
            &'static str,
            &'static str,
            Option<Value>,
            &'static str,
        );
        let changes: [Change; 8] = [
            (
                "faucet-absent",
                "config.hotstuff.devFaucetAddress removed",
                "/config/hotstuff",
                "devFaucetAddress",
                None,
                "devFaucetAddress\" missing",
            ),
            (
                "faucet-zero",
                "config.hotstuff.devFaucetAddress = 0x0000000000000000000000000000000000000000",
                "/config/hotstuff",
                "devFaucetAddress",
                Some(json!(Address::ZERO)),
                "devFaucetAddress is mandatory and must not be the zero address",
            ),
            (
                "reward-not-whole-gwei",
                "config.hotstuff.devBlockReward = \"1000000001\" (wei, not a whole number of gwei)",
                "/config/hotstuff",
                "devBlockReward",
                Some(json!("1000000001")),
                "is not a whole number of gwei",
            ),
            (
                "reward-above-max-gwei",
                "config.hotstuff.devBlockReward = \"18446744073709551616000000000\" (2^64 gwei)",
                "/config/hotstuff",
                "devBlockReward",
                Some(json!("18446744073709551616000000000")),
                "exceeds 2^64-1 gwei",
            ),
            (
                "reward-json-number",
                "config.hotstuff.devBlockReward written as a JSON number",
                "/config/hotstuff",
                "devBlockReward",
                Some(json!(1_000_000_000_000_000_000u64)),
                "devBlockReward: JSON number",
            ),
            (
                "apos-section",
                "config.apos present (the staking reward module)",
                "/config",
                "apos",
                Some(json!({})),
                "unknown or legacy): apos",
            ),
            (
                "eth-el-compat",
                "config.hotstuff.ethELCompat = true (native rewards off)",
                "/config/hotstuff",
                "ethELCompat",
                Some(json!(true)),
                "unknown or legacy): ethELCompat",
            ),
            (
                "fork-after-genesis",
                "config.shanghaiTime = 1 (every fork must be 0)",
                "/config",
                "shanghaiTime",
                Some(json!(1)),
                "config.shanghaiTime 1 must equal config.osakaTime 0",
            ),
        ];
        let listed: Vec<(&str, &str)> = file["refusedConfigs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap(), c["change"].as_str().unwrap()))
            .collect();
        let ours: Vec<(&str, &str)> = changes.iter().map(|c| (c.0, c.1)).collect();
        assert_eq!(listed, ours);
        for (name, _, object, key, value, says) in changes {
            let mut genesis = base.clone();
            let object = genesis
                .pointer_mut(object)
                .and_then(Value::as_object_mut)
                .unwrap();
            match value {
                Some(value) => object.insert(key.into(), value),
                None => object.remove(key),
            };
            let error = n42_chainspec::profile1::profile1_chain_spec(&genesis)
                .map(|_| ())
                .expect_err(name)
                .to_string();
            assert!(error.contains(says), "{name}: {error}");
        }
        // The same for a number a JSON reader holds exactly.
        let mut genesis = base;
        genesis["config"]["hotstuff"]["devBlockReward"] = json!(1_000_000_000);
        let error = n42_chainspec::profile1::profile1_chain_spec(&genesis)
            .map(|_| ())
            .expect_err("a JSON number")
            .to_string();
        assert!(error.contains("devBlockReward"), "{error}");
    }

    /// gov5's P1 reward vectors (`testdata/profile1/gov5/rewards`, a
    /// byte-exact copy of gov5 4fadc0a8): every vector through this node's
    /// derivation (list, per-item RLP, flat root) and through the import
    /// check the block hooks call, which accepts the vector's list and refuses
    /// every mutation of it.
    #[test]
    fn gov5_p1_reward_vectors_match_derivation_and_import_check() {
        use alloy_eips::eip4895::Withdrawal;
        use sha2::Digest;

        let raw = include_bytes!("../testdata/profile1/gov5/rewards/p1_reward_vectors.json");
        assert_eq!(
            hex::encode(sha2::Sha256::digest(raw)),
            "da66fe512e43009d6646bec6c062f8bcee1b7d90285e412a5f5021ce3a5388c8",
            "the vector file is gov5's, byte for byte"
        );
        let file: serde_json::Value = serde_json::from_slice(raw).unwrap();
        assert_eq!(file["schema"], "n42-p1-reward-vectors/1");
        let base: serde_json::Value = serde_json::from_str(include_str!(
            "../../n42-chainspec/testdata/profile1/V1/genesis_8s.json"
        ))
        .unwrap();
        let unhex = |value: &serde_json::Value| {
            hex::decode(value.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let chain = |name: &str| {
            let config = file["configs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|config| config["name"] == name)
                .unwrap();
            let mut genesis = base.clone();
            assert_eq!(genesis["config"]["chainId"], config["chainId"]);
            genesis["config"]["hotstuff"]["devBlockReward"] = config["devBlockReward"].clone();
            genesis["config"]["hotstuff"]["devFaucetAddress"] = config["devFaucetAddress"].clone();
            let (spec, _, genesis_header) =
                n42_chainspec::profile1::profile1_chain_spec(&genesis).unwrap();
            let consensus =
                N42Consensus::new(Arc::new(spec)).with_header_profile(N42HeaderProfile::Gov5H2);
            (consensus, genesis_header)
        };

        // Genesis pays nothing and carries the Ethereum empty trie root.
        let (_, genesis_header) = chain("standard");
        assert_eq!(
            Some(genesis_header.header.withdrawals_root.unwrap().to_string()),
            file["genesis"]["withdrawalsRoot"]
                .as_str()
                .map(str::to_owned)
        );
        assert_eq!(
            genesis_header.header.withdrawals_root,
            Some(EMPTY_ROOT_HASH)
        );

        let vectors = file["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 16);
        let mut unrefused = Vec::new();
        for vector in vectors {
            let name = vector["name"].as_str().unwrap();
            let (consensus, _) = chain(vector["config"].as_str().unwrap());
            let coinbase: Address = vector["header"]["coinbase"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let header = Header {
                number: vector["header"]["number"].as_u64().unwrap(),
                timestamp: vector["header"]["timestamp"].as_u64().unwrap(),
                slot_number: vector["header"]["number"].as_u64(),
                beneficiary: coinbase,
                ..Default::default()
            };
            assert!(consensus.is_profile1_chain(), "{name}");
            consensus.check_profile1_slot(&header).unwrap();

            // Derivation: the list, each item's RLP, the flat root.
            let derived =
                crate::gov5_rewards::gov5_dev_rewards(consensus.chain_spec.genesis(), coinbase)
                    .unwrap();
            let items = vector["rewards"].as_array().unwrap();
            assert_eq!(derived.len(), items.len(), "{name}");
            let mut preimage = Vec::new();
            for (position, (reward, item)) in derived.iter().zip(items).enumerate() {
                assert_eq!(item["index"].as_u64(), Some(position as u64), "{name}");
                assert_eq!(
                    reward.address.to_string().to_lowercase(),
                    item["address"],
                    "{name}"
                );
                assert_eq!(reward.amount.to_string(), item["amountWei"], "{name}");
                assert_eq!(
                    reward.amount.to_be_bytes_trimmed_vec(),
                    unhex(&item["amountBytes"]),
                    "{name}"
                );
                let rlp = unhex(&item["rlp"]);
                assert_eq!(
                    crate::gov5_rewards::gov5_native_rewards_root(std::slice::from_ref(reward)),
                    keccak256(&rlp),
                    "{name}: item RLP"
                );
                preimage.extend_from_slice(&rlp);
            }
            assert_eq!(preimage, unhex(&vector["preimage"]), "{name}");
            let root: B256 = vector["withdrawalsRoot"].as_str().unwrap().parse().unwrap();
            assert_eq!(keccak256(&preimage), root, "{name}: a flat hash");
            assert_eq!(
                crate::gov5_rewards::gov5_native_rewards_root(&derived),
                root,
                "{name}"
            );

            // The withdrawals the body must carry: gwei, index = position.
            let due = crate::gov5_rewards::gov5_rewards_to_withdrawals(&derived).unwrap();
            for (withdrawal, item) in due.iter().zip(items) {
                assert_eq!(withdrawal.amount.to_string(), item["amountGwei"], "{name}");
                assert_eq!(withdrawal.validator_index, 0, "{name}");
            }
            let body = |withdrawals: Option<Vec<Withdrawal>>| alloy_consensus::BlockBody {
                transactions: Vec::new(),
                ommers: Vec::new(),
                withdrawals: withdrawals.map(Into::into),
            };
            consensus
                .check_profile1_rewards(&header, &body(Some(due.clone())))
                .unwrap_or_else(|error| panic!("{name}: the vector's list is refused: {error}"));

            // Every mutation is refused.
            let stranger = Address::repeat_byte(0x77);
            let mut mutations: Vec<(&str, Option<Vec<Withdrawal>>)> = vec![
                ("absent", None),
                ("zero-amount entry added", {
                    let mut w = due.clone();
                    w.push(Withdrawal {
                        index: w.len() as u64,
                        validator_index: 0,
                        address: stranger,
                        amount: 0,
                    });
                    Some(w)
                }),
            ];
            if !due.is_empty() {
                let mut each = |label, change: &dyn Fn(&mut Vec<Withdrawal>)| {
                    let mut w = due.clone();
                    change(&mut w);
                    mutations.push((label, Some(w)));
                };
                // At (2^64-1) gwei, +1 gwei does not fit a withdrawal: -2 instead.
                each("amount +1 gwei", &|w| {
                    w[0].amount = w[0].amount.checked_add(1).unwrap_or(u64::MAX - 1);
                });
                each("amount -1 gwei", &|w| w[1].amount -= 1);
                each("recipient changed", &|w| w[0].address = stranger);
                each("entry dropped", &|w| w.truncate(1));
                each("entry added", &|w| w.push(Withdrawal { index: 2, ..w[1] }));
                each("empty", &|w| w.clear());
                each("withdrawal index", &|w| w[1].index = 7);
                each("validator index", &|w| w[0].validator_index = 1);
                if due[0].address != due[1].address {
                    each("order swapped", &|w| {
                        w.swap(0, 1);
                        w[0].index = 0;
                        w[1].index = 1;
                    });
                }
            } else {
                mutations.push((
                    "entry where none is due",
                    Some(vec![Withdrawal {
                        index: 0,
                        validator_index: 0,
                        address: coinbase,
                        amount: 1,
                    }]),
                ));
            }
            for (label, withdrawals) in mutations {
                let refused = consensus.check_profile1_rewards(&header, &body(withdrawals));
                if !refused.is_err_and(|error| error.to_string().contains("profile 1 (B6)")) {
                    unrefused.push(format!("{name}: {label}"));
                }
            }
        }
        assert!(unrefused.is_empty(), "not refused: {unrefused:#?}");
    }

    /// Off Profile 1 the rewards rule does not apply: a gov5 H2 chain without
    /// `n42Profile` keeps accepting whatever withdrawals its header commits.
    #[test]
    fn rewards_rule_is_profile1_only() {
        let consensus = N42Consensus::new(Arc::new(ChainSpec::<Header>::default()))
            .with_header_profile(N42HeaderProfile::Gov5H2);
        let header = Header {
            number: 1,
            slot_number: Some(1),
            ..Default::default()
        };
        let body = alloy_consensus::BlockBody::<n42_tx_types::N42TxEnvelope> {
            transactions: Vec::new(),
            ommers: Vec::new(),
            withdrawals: None,
        };
        consensus.check_profile1_rewards(&header, &body).unwrap();
    }

    /// A gate that refuses every header, to see where it is consulted.
    #[derive(Debug)]
    struct RefusingGate;

    impl Profile1HeaderCheck for RefusingGate {
        fn check_header_against_parent(
            &self,
            _: &Header,
            _: B256,
            _: &Header,
            _: B256,
        ) -> Result<(), Profile1GateRefusal> {
            Err(Profile1GateRefusal::Invalid("refused by the test gate".to_owned()))
        }
    }

    /// Only an unbound header (the gate's `Unbound`) is a transient error:
    /// every rule refusal, a missing gate and any other error stay permanent
    /// so reth caches the block as invalid.
    #[test]
    fn only_an_unbound_profile1_header_is_transient() {
        let consensus = N42Consensus::new(n42_chainspec::n42_dev_chainspec());
        let gate_error = |refusal| {
            ConsensusError::other(Profile1HeaderGateError {
                number: 1,
                hash: B256::repeat_byte(1),
                refusal,
            })
        };
        let transient = |error: &ConsensusError| {
            <N42Consensus<_> as Consensus<N42Block>>::is_transient_error(&consensus, error)
        };
        assert!(transient(&gate_error(Profile1GateRefusal::Unbound(
            "profile 1 (B12): header layout: block is not held under its Profile-1 header hash"
                .to_owned()
        ))));
        for permanent in [
            gate_error(Profile1GateRefusal::Invalid(
                "profile 1 (B2): seal does not verify".to_owned(),
            )),
            gate_error(Profile1GateRefusal::NoGate),
            // The same words outside the typed error are not a marker.
            ConsensusError::other(std::io::Error::other(
                "not held under its Profile-1 header hash",
            )),
            ConsensusError::TimestampIsInFuture {
                timestamp: 2,
                present_timestamp: 1,
            },
        ] {
            assert!(!transient(&permanent), "{permanent}");
        }
    }

    /// The Profile-1 header gate runs in `validate_header_against_parent`
    /// on a Profile-1 chain only: there a consensus without a gate refuses
    /// every header, and an installed gate's verdict is the hook's. On any
    /// other chain an installed gate is never consulted.
    #[test]
    fn profile1_header_gate_runs_on_profile1_chains_only() {
        let genesis: serde_json::Value = serde_json::from_str(include_str!(
            "../../n42-chainspec/testdata/profile1/V1/genesis_8s.json"
        ))
        .unwrap();
        let (spec, _, genesis_header) =
            n42_chainspec::profile1::profile1_chain_spec(&genesis).unwrap();
        let spec = Arc::new(spec);
        let parent = SealedHeader::new(genesis_header.header.clone(), genesis_header.hash());
        let child = SealedHeader::seal_slow(Header {
            number: 1,
            slot_number: Some(1),
            parent_hash: parent.hash(),
            ..genesis_header.header.clone()
        });
        let ungated = N42Consensus::new(spec.clone()).with_header_profile(N42HeaderProfile::Gov5H2);
        let refused = ungated
            .validate_header_against_parent(&child, &parent)
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("no Profile-1 header gate is installed"),
            "{refused}"
        );
        let gated = ungated.with_profile1_header_gate(Arc::new(RefusingGate));
        let refused = gated
            .validate_header_against_parent(&child, &parent)
            .unwrap_err();
        assert!(
            refused.to_string().contains("refused by the test gate"),
            "{refused}"
        );

        // Not a Profile-1 chain: the same verdict with or without a gate.
        let replay_header = |number, parent_hash, timestamp| Header {
            parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            difficulty: U256::ZERO,
            number,
            gas_limit: 30_000_000,
            timestamp,
            extra_data: Bytes::from(vec![0_u8; 32]),
            base_fee_per_gas: Some(0),
            withdrawals_root: Some(keccak256([])),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
            ..Default::default()
        };
        let parent = SealedHeader::seal_slow(replay_header(1, B256::repeat_byte(0x11), 4));
        let child = SealedHeader::seal_slow(replay_header(2, parent.hash(), 8));
        for profile in [N42HeaderProfile::Ethereum, N42HeaderProfile::Gov5H2] {
            let plain = N42Consensus::new(Arc::new(ChainSpec::<Header>::default()))
                .with_header_profile(profile);
            let gated = plain
                .clone()
                .with_profile1_header_gate(Arc::new(RefusingGate));
            assert!(!gated.is_profile1_chain());
            assert_eq!(
                format!(
                    "{:?}",
                    gated.validate_header_against_parent(&child, &parent)
                ),
                format!(
                    "{:?}",
                    plain.validate_header_against_parent(&child, &parent)
                ),
                "{profile:?}"
            );
        }
    }
}
