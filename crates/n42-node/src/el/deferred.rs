//! The Profile-1 deferred proposal check over reth's state (design 3.4): the
//! carried fields of a proposed block against this node's result for its
//! parent, and the includability of its transactions against the parent's
//! post-state ([`n42_consensus_service::deferred_check`], gov5's
//! `CheckDeferredBlock`). It reads; it never executes.

use std::sync::Arc;

use alloy_consensus::transaction::SignerRecoverable as _;
use alloy_eips::Decodable2718 as _;
use alloy_primitives::B256;
use alloy_rpc_types_engine::ExecutionData;
use n42_consensus_service::deferred_check::{
    BlockTx, CheckId, DeferredCheck, IntrinsicRules, PlanHeader, PlanTx, Refusal, SenderState,
    check_sender_states, deferred_tx_plan, envelope_refused,
};
use rayon::prelude::*;
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
use reth_evm::SenderRecoveryCache;
use reth_primitives_traits::transaction::signed::RecoveryError;
use reth_storage_api::StateProviderBox;

/// The fork rules intrinsic gas depends on at `number` / `timestamp`.
pub(crate) fn intrinsic_rules<C: EthChainSpec + EthereumHardforks + ?Sized>(
    spec: &C,
    number: u64,
    timestamp: u64,
) -> IntrinsicRules {
    IntrinsicRules {
        homestead: spec.is_homestead_active_at_block(number),
        istanbul: spec.is_istanbul_active_at_block(number),
        shanghai: spec.is_shanghai_active_at_timestamp(timestamp),
        prague: spec.is_prague_active_at_timestamp(timestamp),
        glamsterdam: n42_execution::profile1_amsterdam_execution_at(spec)
            .is_some_and(|at| at <= timestamp),
    }
}

/// The check's view of a transaction (authorities recovered later, by stage 3).
pub(crate) fn plan_tx(
    tx: &n42_tx_types::N42TxEnvelope,
    sender: Result<alloy_primitives::Address, String>,
) -> PlanTx {
    n42_consensus_service::deferred_check::plan_tx(tx, sender)
}

/// A sender's state as the deferred rules read it.
pub(crate) fn sender_state(account: reth_primitives_traits::Account) -> SenderState {
    SenderState {
        nonce: account.nonce,
        balance: account.balance,
        code_hash: account.bytecode_hash,
    }
}

/// Up to this many uncached senders are recovered on the check's own
/// thread (about 30 us each) rather than on the rayon pool.
const SERIAL_RECOVERY_MAX: usize = 32;

type OpenState = dyn Fn(B256) -> Option<StateProviderBox> + Send + Sync;

/// The committee pool of a chain's genesis (`hotstuff.committeePool`), or
/// why it could not be derived.
type CommitteePool = Result<Option<Arc<n42_consensus::SimulatedCommitteePool>>, String>;

/// Checks proposed Profile-1 blocks without executing them.
#[derive(Clone)]
pub struct DeferredChecker {
    chain_spec: Arc<ChainSpec>,
    open: Arc<OpenState>,
    /// reth's shared secp256k1 sender cache (filled by the transaction
    /// ingress and the engine's payload conversion); `None` recovers every
    /// sender here.
    senders: Option<SenderRecoveryCache>,
    /// The payload conversion import runs (`payload_header`).
    payloads: crate::engine_validator::N42EngineValidator<ChainSpec>,
    /// The committee pool import verifies `parentBeaconBlockRoot` with
    /// (`committee_evidence`): the process-wide pool of the genesis,
    /// derived on first use.
    committee_pool: Arc<std::sync::OnceLock<CommitteePool>>,
    /// Replaces the committee pool as the source of the parent's link
    /// (`committee_evidence`), for a test whose parent is not a real block.
    committee_link: Option<Arc<CommitteeLink>>,
    /// Replaces the installed `hotstuff.maxBlockBytes` (`block_size`).
    max_block_bytes: Option<u64>,
}

/// The committee link a child of `(number - 1, parent)` must carry as its
/// `parentBeaconBlockRoot`; `None` for none (a child of genesis).
type CommitteeLink = dyn Fn(u64, B256) -> Result<Option<B256>, String> + Send + Sync;

/// Where a deferred check spent its time, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DeferredCheckTimings {
    /// Header lookup and the carried-fields comparison.
    pub carried_ms: f64,
    /// Decoding the transactions and recovering their senders.
    pub senders_ms: f64,
    /// The stateless plan (`deferred_tx_plan`).
    pub plan_ms: f64,
    /// Opening the parent's post-state.
    pub open_ms: f64,
    /// The senders' nonce, balance and code reads.
    pub state_ms: f64,
    /// Transactions whose sender came from a cache.
    pub cached_senders: usize,
    /// Transactions in the block.
    pub transactions: usize,
}

/// The sender of `tx` if a cache holds it. The caches hold only senders
/// recovered (and so verified) from the transaction with that hash, with
/// the same rules as `recover_signer`; a failed recovery is never cached.
fn cached_sender(
    cache: Option<&SenderRecoveryCache>,
    tx: &n42_tx_types::N42TxEnvelope,
) -> Option<alloy_primitives::Address> {
    match tx {
        n42_tx_types::N42TxEnvelope::Eth(eth) => cache?.get(eth.tx_hash()),
        n42_tx_types::N42TxEnvelope::Falcon(falcon) => cache?.get(falcon.hash()),
        n42_tx_types::N42TxEnvelope::AltSig(alt) => {
            n42_tx_types::AltSigSenderCache::global().get(alt.hash())
        }
    }
}

/// `recover_signer`, filing the sender in the cache the import reads.
fn recover_sender(
    cache: Option<&SenderRecoveryCache>,
    tx: &n42_tx_types::N42TxEnvelope,
) -> Result<alloy_primitives::Address, RecoveryError> {
    match tx {
        n42_tx_types::N42TxEnvelope::Eth(_) | n42_tx_types::N42TxEnvelope::Falcon(_) => match cache
        {
            Some(cache) => cache.recover(tx),
            None => tx.recover_signer(),
        },
        n42_tx_types::N42TxEnvelope::AltSig(alt) => tx.recover_signer().inspect(|sender| {
            n42_tx_types::AltSigSenderCache::global().insert(*alt.hash(), *sender)
        }),
    }
}

impl DeferredChecker {
    /// `open` gives the post-state of a block this node has executed.
    pub fn new(
        chain_spec: Arc<ChainSpec>,
        open: impl Fn(B256) -> Option<StateProviderBox> + Send + Sync + 'static,
    ) -> Self {
        Self {
            payloads: crate::engine_validator::N42EngineValidator::new(
                chain_spec.clone(),
                n42_consensus::N42HeaderProfile::Gov5H2,
            ),
            chain_spec,
            open: Arc::new(open),
            senders: None,
            committee_pool: Arc::default(),
            committee_link: None,
            max_block_bytes: None,
        }
    }

    /// Takes the parent's committee link from `link` (child number, parent
    /// hash) instead of the genesis's committee pool: for a test whose
    /// parent is synthetic (n42-rs's vectors fix it by label).
    pub fn with_committee_link(
        mut self,
        link: impl Fn(u64, B256) -> Result<Option<B256>, String> + Send + Sync + 'static,
    ) -> Self {
        self.committee_link = Some(Arc::new(link));
        self
    }

    /// Bounds blocks by `max_block_bytes` instead of the installed
    /// `hotstuff.maxBlockBytes`.
    pub fn with_max_block_bytes(mut self, max_block_bytes: u64) -> Self {
        self.max_block_bytes = Some(max_block_bytes);
        self
    }

    /// The committee pool import's consensus uses: the same process-wide
    /// pool of the genesis's `hotstuff.committeePool`
    /// (`crate::components`), `None` when the genesis has none.
    fn committee_pool(&self) -> &CommitteePool {
        self.committee_pool.get_or_init(|| {
            match n42_consensus::CommitteePoolConfig::from_genesis(self.chain_spec.genesis()) {
                Ok(Some(config)) => n42_consensus::shared_committee_pool(&config)
                    .map(Some)
                    .map_err(|error| error.to_string()),
                Ok(None) => Ok(None),
                Err(error) => Err(error.to_string()),
            }
        })
    }

    /// Reads and fills reth's shared sender cache.
    pub fn with_sender_recovery_cache(mut self, cache: Option<SenderRecoveryCache>) -> Self {
        self.senders = cache;
        self
    }

    fn rules(&self, number: u64, timestamp: u64) -> IntrinsicRules {
        intrinsic_rules(self.chain_spec.as_ref(), number, timestamp)
    }

    /// The check (blocking: sender recovery and state reads).
    pub fn check(&self, payload: &ExecutionData) -> DeferredCheck {
        self.check_timed(payload).0
    }

    /// [`Self::check`] and where it spent its time.
    pub fn check_timed(&self, payload: &ExecutionData) -> (DeferredCheck, DeferredCheckTimings) {
        let hash = payload.block_hash();
        let mut timings = DeferredCheckTimings::default();
        let result = self.check_inner(payload, &mut timings);
        for (stage, ms) in [
            ("carried", timings.carried_ms),
            ("senders", timings.senders_ms),
            ("plan", timings.plan_ms),
            ("open", timings.open_ms),
            ("state", timings.state_ms),
        ] {
            metrics::histogram!("n42_deferred_check_stage_ms", "stage" => stage).record(ms);
        }
        metrics::counter!("n42_deferred_check_senders_total", "source" => "cache")
            .increment(timings.cached_senders as u64);
        metrics::counter!("n42_deferred_check_senders_total", "source" => "recovered")
            .increment((timings.transactions - timings.cached_senders) as u64);
        tracing::info!(
            target: "n42::profile1",
            %hash,
            transactions = timings.transactions,
            cached_senders = timings.cached_senders,
            carried_ms = format_args!("{:.2}", timings.carried_ms),
            senders_ms = format_args!("{:.2}", timings.senders_ms),
            plan_ms = format_args!("{:.2}", timings.plan_ms),
            open_ms = format_args!("{:.2}", timings.open_ms),
            state_ms = format_args!("{:.2}", timings.state_ms),
            "deferred check stages"
        );
        let outcome = match &result {
            DeferredCheck::Checked => "checked",
            DeferredCheck::Retry(_) => "retry",
            DeferredCheck::Refused(_) => "refused",
            DeferredCheck::Unsupported => "unsupported",
        };
        metrics::counter!("n42_deferred_check_total", "outcome" => outcome).increment(1);
        if let DeferredCheck::Refused(reason) = &result {
            let kind = if CheckId::of_reason(reason) == Some(CheckId::DeferredFields) {
                "deferred_result"
            } else {
                "includability"
            };
            metrics::counter!("n42_blocks_refused_total", "reason" => kind).increment(1);
            tracing::warn!(target: "n42::profile1", %hash, %reason, "deferred check REFUSED the proposal");
        }
        (result, timings)
    }

    fn check_inner(
        &self,
        payload: &ExecutionData,
        timings: &mut DeferredCheckTimings,
    ) -> DeferredCheck {
        let elapsed_ms = |since: std::time::Instant| since.elapsed().as_secs_f64() * 1000.0;
        let started = std::time::Instant::now();
        let hash = payload.block_hash();
        let parent = payload.parent_hash();
        // The rule runs whatever the arrival order: a block this node has
        // already imported (or built) is judged exactly as one it has not.
        // The rule reads the parent's post-state by the parent's hash, never
        // the latest state, so the block's own execution does not change the
        // verdict (gov5's skip of an applied block guarded a read of the
        // latest state, which this check does not make).
        let Some(header) = n42_consensus::remembered_profile1_header(&hash) else {
            return DeferredCheck::Retry("the block's header is not admitted here".into());
        };
        if header.header.parent_hash != parent {
            return DeferredCheck::Refused("the payload's parent is not the header's".into());
        }
        let Some(parent_fields) = n42_consensus::executed_fields(&parent) else {
            return DeferredCheck::Retry(format!("the result of parent {parent} is not known here"));
        };
        let link = n42_consensus::deferred_depth::ParentLink {
            number: header.header.number.saturating_sub(1),
            hash: parent,
            parent_hash: B256::ZERO,
        };
        let expected = match n42_consensus::deferred_depth::expected_fields(
            &link,
            1,
            parent_fields,
            n42_consensus::executed_fields,
        ) {
            Ok(expected) => expected,
            Err(error) => return DeferredCheck::Retry(error.to_string()),
        };
        let carried = n42_consensus::ExecutedFields::carried_by(&header.header);
        if let Some(field) = carried.first_difference(&expected) {
            // The cross-client divergence line, one per differing field,
            // before the refusal reaches the vote (P1 draft 13.2).
            n42_consensus::log_deferred_mismatch(
                &n42_consensus::MismatchSite::of_header(
                    &header.header,
                    hash,
                    n42_consensus::proposal_context(&hash),
                ),
                &carried,
                &expected,
            );
            return DeferredCheck::Refused(
                Refusal::new(
                    CheckId::DeferredFields,
                    None,
                    format!("carried {field} is not this node's result for parent {parent}"),
                )
                .to_string(),
            );
        }

        timings.carried_ms = elapsed_ms(started);
        let number = header.header.number;
        let transactions = &payload.payload.as_v1().transactions;

        // The header/body binding, before the per-transaction rule: the body
        // checked is the one the voted hash commits to, and so are the
        // rewards.
        if let Err(verdict) = self.check_binding(&header, payload) {
            return verdict;
        }
        if let Err(error) = n42_chainspec::profile1::check_profile1_block_time(
            self.chain_spec.genesis(),
            header.header.timestamp,
        ) {
            let refusal = Refusal::new(CheckId::HeaderForm, None, error.to_string());
            return DeferredCheck::Refused(refusal.to_string());
        }
        // The rules model Profile 1's fork set (Osaka from genesis, then
        // Amsterdam's execution set); anything else waits for the import.
        let rules = self.rules(number, header.header.timestamp);
        if !rules.profile1() {
            return DeferredCheck::Retry(
                "the includability rule models Profile 1's fork set only".into(),
            );
        }

        // Decode on this thread, take the senders the ingress or the import
        // already recovered, and recover only the rest in parallel: a block
        // of gossiped transactions never waits for the rayon pool the import
        // is busy in. A transaction stage 0 refuses before its signature
        // (type, chain id) is not recovered.
        let senders_started = std::time::Instant::now();
        let chain_id = self.chain_spec.chain().id();
        let pq_limit = n42_chainspec::native::pq_tx_limit(
            n42_chainspec::native::pq_tx_block(self.chain_spec.genesis())
                .ok()
                .flatten(),
            number,
            header.header.gas_limit,
        );
        let cache = self.senders.as_ref();
        let decoded: Vec<Result<n42_tx_types::N42TxEnvelope, String>> = transactions
            .iter()
            .map(|raw| {
                n42_tx_types::N42TxEnvelope::decode_2718_exact(raw.as_ref())
                    .map_err(|error| error.to_string())
            })
            .collect();
        timings.transactions = decoded.len();
        let mut senders: Vec<Option<Result<alloy_primitives::Address, String>>> = decoded
            .iter()
            .map(|tx| match tx {
                Err(_) => Some(Err("does not decode".into())),
                Ok(tx) if envelope_refused(tx, chain_id, pq_limit) => {
                    Some(Err("type or chain id refused".into()))
                }
                Ok(tx) => cached_sender(cache, tx).map(Ok),
            })
            .collect();
        let misses: Vec<usize> = (0..decoded.len())
            .filter(|&index| senders[index].is_none())
            .collect();
        timings.cached_senders = decoded.len() - misses.len();
        let recover = |&index: &usize| match &decoded[index] {
            Ok(tx) => recover_sender(cache, tx).map_err(|error| error.to_string()),
            Err(error) => Err(error.clone()),
        };
        // A few misses (a lossy cache slot, a transaction that skipped the
        // ingress) cost less here than a wait for a busy pool.
        let recovered: Vec<_> = if misses.len() <= SERIAL_RECOVERY_MAX {
            misses.iter().map(recover).collect()
        } else {
            misses.par_iter().map(recover).collect()
        };
        for (index, sender) in misses.into_iter().zip(recovered) {
            senders[index] = Some(sender);
        }
        let block_txs: Vec<BlockTx> = decoded
            .iter()
            .zip(senders)
            .map(|(tx, sender)| {
                let sender = sender.expect("every sender is cached, recovered or refused");
                tx.as_ref().map(|tx| plan_tx(tx, sender)).map_err(Clone::clone)
            })
            .collect();
        timings.senders_ms = elapsed_ms(senders_started);
        let plan_started = std::time::Instant::now();
        let plan_header = PlanHeader {
            number,
            gas_limit: header.header.gas_limit,
            base_fee: header.header.base_fee_per_gas,
            chain_id,
            pq_limit,
            amsterdam: rules.glamsterdam,
        };
        let plan = deferred_tx_plan(plan_header, &block_txs);
        timings.plan_ms = elapsed_ms(plan_started);
        let plan = match plan {
            Ok(plan) => plan,
            Err(refusal) => return DeferredCheck::Refused(refusal.to_string()),
        };
        if plan.is_empty() {
            return DeferredCheck::Checked;
        }
        let open_started = std::time::Instant::now();
        let state = (self.open)(parent);
        timings.open_ms = elapsed_ms(open_started);
        let Some(state) = state else {
            return DeferredCheck::Retry(format!("the post-state of parent {parent} is not open here"));
        };
        let state_started = std::time::Instant::now();
        let checked = check_sender_states(number, &plan, |address| {
            state
                .basic_account(address)
                .map(|account| account.map(sender_state))
        });
        timings.state_ms = elapsed_ms(state_started);
        match checked {
            Ok(()) => DeferredCheck::Checked,
            Err(Ok(error)) => DeferredCheck::Retry(format!("state read: {error}")),
            Err(Err(refusal)) => DeferredCheck::Refused(refusal.to_string()),
        }
    }

    /// The header/body binding ids, in order: `tx_root` (the header's
    /// transactions root is the root of the payload's transactions),
    /// `rewards_root` (the header's withdrawals root is the rewards root of
    /// this node's rewards for the block, and of the payload's
    /// withdrawals), `payload_header` (import's own conversion of the
    /// payload, every field, rebuilds the voted block), `committee_evidence`
    /// (import's committee-evidence link of `parentBeaconBlockRoot`) and
    /// `block_size` (the block import builds is within
    /// `hotstuff.maxBlockBytes`, AM2, as the import measures it).
    pub(crate) fn check_binding(
        &self,
        header: &n42_chainspec::profile1::Profile1Header,
        payload: &ExecutionData,
    ) -> Result<(), DeferredCheck> {
        self.check_binding_ids(header, payload)
            .map_err(|refusal| refusal.map_or_else(DeferredCheck::Retry, |refusal| {
                DeferredCheck::Refused(refusal.to_string())
            }))
    }

    /// Whether the contents of `payload` are those of the block whose hash it
    /// declares. False says nothing about that block, only that these are
    /// not its contents.
    ///
    /// What the hash doesn't cover counts too: the versioned hashes, and the
    /// indices of the withdrawals. A block whose own transactions don't decode
    /// or whose rewards are wrong is still that block; the check refuses it.
    pub fn is_its_block(&self, payload: &ExecutionData) -> bool {
        use crate::sinks::WithdrawalSource as _;
        use reth_engine_primitives::PayloadValidator;
        type Validator<C> = crate::engine_validator::N42EngineValidator<C>;
        type Types = crate::engine_types::N42EngineTypes;
        let v1 = payload.payload.as_v1();
        let binds = match <Validator<ChainSpec> as PayloadValidator<Types>>::convert_payload_to_block(
            &self.payloads,
            payload.clone(),
        ) {
            Ok(block) => block.hash() == payload.block_hash(),
            Err(_) => {
                v1.transactions
                    .iter()
                    .any(|raw| n42_tx_types::N42TxEnvelope::decode_2718_exact(raw).is_err())
                    && crate::engine_validator::profile1_header_binds(payload)
            }
        };
        let Ok(rewards) = crate::sinks::Gov5WithdrawalSource::from_genesis(
            self.chain_spec.genesis(),
            v1.fee_recipient,
        ) else {
            return binds;
        };
        let paid = rewards.withdrawals_for_block(v1.block_number);
        let body = payload.payload.withdrawals().map_or(&[][..], Vec::as_slice);
        let to_rewards = n42_consensus::gov5_withdrawals_to_rewards;
        binds && (body == paid.as_slice() || to_rewards(body) != to_rewards(&paid))
    }

    /// [`Self::check_binding`]: `Err(Err(reason))` when it cannot decide.
    fn check_binding_ids(
        &self,
        native: &n42_chainspec::profile1::Profile1Header,
        payload: &ExecutionData,
    ) -> Result<(), Result<Refusal, String>> {
        let header = &native.header;
        let refuse = |id, message: String| Err(Ok(Refusal::new(id, None, message)));
        use crate::sinks::WithdrawalSource as _;
        let number = header.number;
        let transactions = &payload.payload.as_v1().transactions;
        let root = alloy_consensus::proofs::ordered_trie_root_with_encoder(
            transactions,
            |tx: &alloy_primitives::Bytes, buf| buf.extend_from_slice(tx),
        );
        if root != header.transactions_root {
            return refuse(
                CheckId::TxRoot,
                format!(
                    "block {number}: the payload's transactions root {root}, the header commits {}",
                    header.transactions_root
                ),
            );
        }
        // rewards_root, rewards_body: the rewards the block pays (this
        // node's derivation for the header's coinbase, the builder's own),
        // against the header's commitment and the payload's withdrawals.
        let paid = crate::sinks::Gov5WithdrawalSource::from_genesis(
            self.chain_spec.genesis(),
            header.beneficiary,
        )
        .map_err(|error| {
            Ok(Refusal::new(CheckId::RewardsRoot, None, format!("no rewards rule: {error}")))
        })?
        .withdrawals_for_block(number);
        let body = payload.payload.withdrawals().map_or(&[][..], Vec::as_slice);
        n42_consensus_service::deferred_check::check_rewards(
            number,
            header.withdrawals_root,
            &n42_consensus::gov5_withdrawals_to_rewards(body),
            &n42_consensus::gov5_withdrawals_to_rewards(&paid),
        )
        .map_err(Ok)?;
        // Withdrawals carry an index and a validator index a reward has not:
        // the payload's are exactly the ones the paid rewards make.
        if body != paid.as_slice() {
            return refuse(
                CheckId::RewardsBody,
                format!("block {number}: the payload's withdrawals are not the paid rewards'"),
            );
        }
        // payload_header: import's own conversion (`N42EngineValidator::
        // convert_payload_to_block`: the payload's every field, the
        // sidecar's parent beacon root and requests, the body's rewards root,
        // `slotNumber` and the admitted registry root) must rebuild the
        // voted block. A body that does not decode cannot be rebuilt; stage
        // 0 refuses it as `tx_decode`.
        let hash = payload.block_hash();
        let rebuilt = <crate::engine_validator::N42EngineValidator<ChainSpec> as
            reth_engine_primitives::PayloadValidator<crate::engine_types::N42EngineTypes>>::convert_payload_to_block(
            &self.payloads,
            payload.clone(),
        );
        match rebuilt {
            Ok(block) if block.hash() == hash => {}
            Ok(block) => {
                return refuse(
                    CheckId::PayloadHeader,
                    format!("block {number}: the payload rebuilds block {}, not {hash}", block.hash()),
                );
            }
            Err(_)
                if transactions.iter().any(|raw| {
                    n42_tx_types::N42TxEnvelope::decode_2718_exact(raw.as_ref()).is_err()
                }) => {}
            Err(error) => {
                return refuse(
                    CheckId::PayloadHeader,
                    format!("block {number}: the payload does not rebuild block {hash}: {error}"),
                );
            }
        }
        // committee_evidence: the link import verifies
        // (`N42Consensus::validate_header_against_parent`), with the same
        // pool and the parent's header fields import reads.
        if let Some(link) = &self.committee_link {
            let expected = link(number, header.parent_hash).map_err(Err)?;
            if header.parent_beacon_block_root.unwrap_or_default() != expected.unwrap_or_default() {
                return refuse(
                    CheckId::CommitteeEvidence,
                    format!(
                        "block {number}: parentBeaconBlockRoot {:?}, the parent's link {expected:?}",
                        header.parent_beacon_block_root
                    ),
                );
            }
        } else {
            match self.committee_pool() {
                Err(error) => return Err(Err(format!("committee pool: {error}"))),
                Ok(None) => {}
                Ok(Some(pool)) => {
                    let parent_number = number.saturating_sub(1);
                    let parent_receipts_root = if parent_number == 0 {
                        self.chain_spec.genesis_header().receipts_root
                    } else {
                        match n42_consensus::remembered_profile1_header(&header.parent_hash) {
                            Some(parent) => parent.header.receipts_root,
                            None => {
                                return Err(Err(format!(
                                    "the header of parent {} is not admitted here",
                                    header.parent_hash
                                )));
                            }
                        }
                    };
                    if let Err(error) = pool.verify_parent_link(
                        number,
                        header.parent_beacon_block_root,
                        parent_number,
                        &header.parent_hash,
                        &parent_receipts_root,
                    ) {
                        return refuse(CheckId::CommitteeEvidence, format!("block {number}: {error}"));
                    }
                }
            }
        }
        // block_size: the gov5 wire block `[header, transactions,
        // verifiers, rewards]` within `hotstuff.maxBlockBytes` (B15), the
        // measure import applies too (`n42_consensus::profile1_wire`).
        let limit = self.max_block_bytes.or_else(|| {
            n42_chainspec::profile1::profile1_config().map(|config| config.max_block_bytes)
        });
        if let Some(limit) = limit {
            let header_length = n42_consensus::gov5_native_header_rlp(&payload.block_hash())
                .map_or_else(|| native.encode().len(), |raw| raw.len());
            let length = n42_consensus::profile1_block_wire_length(
                header_length,
                transactions,
                &n42_consensus::gov5_withdrawals_to_rewards(body),
            );
            if u64::try_from(length).unwrap_or(u64::MAX) > limit {
                return refuse(
                    CheckId::BlockSize,
                    format!("block {number}: {length} wire bytes, above maxBlockBytes {limit}"),
                );
            }
        }
        Ok(())
    }
}
