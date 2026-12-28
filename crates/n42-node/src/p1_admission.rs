//! Profile 1 pool admission (refusals of transactions no Profile-1 block
//! can carry), the eviction that goes with it, and the `pending`
//! transaction count.
//!
//! Normative text: n42-rs `docs/P1_INCLUDABILITY_DRAFT.md` section 5.1
//! ("Pool admission on Profile 1", rounds 6 and 7; rulings n42-b2,
//! 2026-12-06).
//!
//! - **Admission** ([`Rules`]). On Profile 1 the pool refuses, each with
//!   -32000 and its agreed message ([`Profile1Refusal`]): a legacy
//!   transaction without a chain id (item 7); a type-4 transaction one of
//!   whose authorization tuples recovers (EIP-7702's bounds,
//!   [`recover_authority`]) to its own sender (item 1); a transaction whose
//!   sender has code in the pool's current state, a delegation designator
//!   included (item 8). The block rules refuse every block carrying one, so
//!   it could never be included. The check is the pool validator's
//!   additional stateless check ([`crate::pool::N42PoolBuilder`]), so it
//!   covers every path into the pool: local RPC, network import and
//!   transaction forward (both through [`crate::tx_bridge`]), re-injection
//!   after a reorg (reth `maintain.rs`, `add_external_transactions`) and the
//!   reload of the local transactions backup at start-up (reth
//!   `maintain.rs`, `load_and_reinsert_transactions`). The trusted ingest,
//!   which skips the validator, applies it too ([`crate::ingest`],
//!   [`installed`]). The pool is in memory: the backup file is the only
//!   state it carries across a restart, so the reload is also the eviction
//!   of such transactions pooled by an older binary.
//! - **Eviction** of item 8 ([`evict_on_canonical_updates`]): when a block
//!   gives an account code (a delegation lands), that account's pooled
//!   transactions leave the pool on the same canonical-state update.
//! - The cross-transaction case (an authority that sends another
//!   transaction) is not refused here: both are admitted and the builder
//!   includes one and defers the other.
//! - **Pending count.** `eth_getTransactionCount(address, "pending")` is the
//!   sender's nonce in the latest canonical state plus its consecutive pooled
//!   transactions ([`pending_transaction_count`]), never the state of reth's
//!   locally built pending block, which executes pooled authorizations and
//!   so counts their nonce bumps ([`pending_nonce_module`]).

use crate::native_pool::N42PooledTransaction;
use alloy_consensus::{Transaction as _, Typed2718 as _};
use alloy_eips::eip7702::SignedAuthorization;
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use alloy_rpc_types_eth::BlockId;
use futures::{Stream, StreamExt};
use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
use n42_consensus_service::deferred_check::recover_authority;
use reth_chain_state::CanonStateNotification;
use reth_execution_types::ExecutionOutcome;
use reth_primitives_traits::NodePrimitives;
use reth_rpc_eth_api::{RpcNodeCore, helpers::EthState};
use reth_storage_api::{AccountReader, BlockNumReader, StateProviderFactory};
use reth_transaction_pool::{
    PoolTransaction, TransactionOrigin, TransactionPool,
    error::{InvalidPoolTransactionError, PoolTransactionError},
};
use std::{
    collections::VecDeque,
    sync::{Arc, RwLock},
};
use tracing::info;

/// The JSON-RPC error message (code -32000) of a refused self-sponsored
/// authorization, byte-identical in all three clients (section 5.1 item 1).
pub const SELF_SPONSORED_AUTHORIZATION: &str =
    "self-sponsored authorization is not includable on Profile 1";

/// The message of a refused legacy transaction without a chain id
/// (section 5.1 item 7).
pub const LEGACY_WITHOUT_CHAIN_ID: &str =
    "legacy transaction without chain id is not includable on Profile 1";

/// The message of a refused transaction whose sender has code, an EIP-7702
/// delegation designator included (section 5.1 item 8).
pub const SENDER_WITH_CODE: &str = "sender with code or delegation is not includable on Profile 1";

/// A Profile-1 admission refusal (section 5.1 items 1, 7 and 8). Each
/// answers a local submission with -32000 and its agreed message.
///
/// Not a bad transaction: its signature and form are valid, only the
/// Profile-1 block rule makes it unincludable, so a peer that relays it is
/// not penalised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Profile1Refusal {
    /// A type-4 transaction one of whose tuples recovers to its sender
    /// (stage 3 `authority_is_sender`).
    #[error("{}", SELF_SPONSORED_AUTHORIZATION)]
    SelfSponsoredAuthorization,
    /// A legacy transaction without a chain id (stage 0 `chain_id`, O1).
    #[error("{}", LEGACY_WITHOUT_CHAIN_ID)]
    LegacyWithoutChainId,
    /// A sender with non-empty code in the pool's current state (stage 4
    /// `sender_code`).
    #[error("{}", SENDER_WITH_CODE)]
    SenderWithCode,
    /// A 0x05 transaction the next block may not carry yet (every chain).
    #[error("transaction type 0x05 is not valid in the next block")]
    PqTxNotValidYet,
}

impl PoolTransactionError for Profile1Refusal {
    fn is_bad_transaction(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Profile1Refusal {
    /// The refusal `error` carries, if it is one.
    pub fn of(error: &InvalidPoolTransactionError) -> Option<Self> {
        match error {
            InvalidPoolTransactionError::Other(other) => {
                other.as_any().downcast_ref::<Self>().copied()
            }
            _ => None,
        }
    }

    /// The `reason` label of `n42_tx_import_refused_total` for a network
    /// transaction refused this way.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::SelfSponsoredAuthorization => "p1_self_sponsored_authorization",
            Self::LegacyWithoutChainId => "p1_legacy_without_chain_id",
            Self::SenderWithCode => "p1_sender_with_code",
            Self::PqTxNotValidYet => "pq_tx_not_valid_yet",
        }
    }

    fn into_error(self) -> InvalidPoolTransactionError {
        InvalidPoolTransactionError::Other(Box::new(self))
    }
}

/// Whether one of `authorizations` recovers to `sender`. Tuples are
/// recovered in order and the scan stops at the first match; a tuple that
/// does not recover is ignored, as execution and stage 3 ignore it.
pub fn is_self_sponsored(sender: Address, authorizations: &[SignedAuthorization]) -> bool {
    authorizations
        .iter()
        .any(|authorization| recover_authority(authorization) == Some(sender))
}

/// Whether a code hash is non-empty code (a delegation designator included).
pub fn is_code(code_hash: B256) -> bool {
    code_hash != KECCAK256_EMPTY && code_hash != B256::ZERO
}

/// Whether an address has code in the pool's current state.
pub type SenderCodeFn = Arc<dyn Fn(&Address) -> bool + Send + Sync>;

/// [`SenderCodeFn`] over `provider`'s latest state, the state the pool
/// validator reads. A read error answers "no code": the validator's own
/// state read then reports it.
pub fn sender_code_from<P>(provider: P) -> SenderCodeFn
where
    P: StateProviderFactory + Send + Sync + 'static,
{
    Arc::new(move |address| {
        provider
            .latest()
            .ok()
            .and_then(|state| state.basic_account(address).ok().flatten())
            .and_then(|account| account.bytecode_hash)
            .is_some_and(is_code)
    })
}

/// Whether the next block may carry a 0x05 transaction.
pub type PqTxValidFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// [`PqTxValidFn`] of a chain whose genesis names `pq_tx_block`.
pub fn pq_tx_valid_from<P>(provider: P, pq_tx_block: u64) -> PqTxValidFn
where
    P: BlockNumReader + Sync + 'static,
{
    Arc::new(move || {
        provider
            .best_block_number()
            .is_ok_and(|best| best + 1 >= pq_tx_block)
    })
}

/// The admission rules of a chain: the height of 0x05 on every chain; on
/// Profile 1, section 5.1 items 1, 7 and 8 too.
#[derive(Clone, Default)]
pub struct Rules {
    /// Whether the chain is Profile 1.
    pub profile1: bool,
    /// The sender-code read of item 8 (`None`: item 8 is not checked).
    pub sender_code: Option<SenderCodeFn>,
    /// The height rule of 0x05 (`None`: the type is never valid).
    pub pq_tx_valid: Option<PqTxValidFn>,
}

impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rules")
            .field("profile1", &self.profile1)
            .field("sender_code", &self.sender_code.is_some())
            .field("pq_tx", &self.pq_tx_valid.is_some())
            .finish()
    }
}

impl Rules {
    /// Profile 1 with the sender-code read `sender_code`.
    pub fn profile1(sender_code: SenderCodeFn) -> Self {
        Self {
            profile1: true,
            sender_code: Some(sender_code),
            pq_tx_valid: None,
        }
    }

    /// The refusal for `tx`, if any: the stateless ones first, then the
    /// sender's code (one state read).
    pub fn refusal(&self, tx: &N42PooledTransaction) -> Option<Profile1Refusal> {
        if tx.ty() == n42_tx_types::FALCON_TX_TYPE_ID
            && !self.pq_tx_valid.as_ref().is_some_and(|valid| valid())
        {
            return Some(Profile1Refusal::PqTxNotValidYet);
        }
        if !self.profile1 {
            return None;
        }
        if tx.chain_id().is_none() {
            return Some(Profile1Refusal::LegacyWithoutChainId);
        }
        if tx
            .authorization_list()
            .is_some_and(|list| is_self_sponsored(tx.sender(), list))
        {
            return Some(Profile1Refusal::SelfSponsoredAuthorization);
        }
        if self
            .sender_code
            .as_ref()
            .is_some_and(|has_code| has_code(&tx.sender()))
        {
            return Some(Profile1Refusal::SenderWithCode);
        }
        None
    }

    /// [`Self::refusal`] as a pool error.
    pub fn check(&self, tx: &N42PooledTransaction) -> Result<(), InvalidPoolTransactionError> {
        self.refusal(tx)
            .map_or(Ok(()), |refusal| Err(refusal.into_error()))
    }
}

/// The pool validator's additional stateless check: the up-front cost
/// overflow (every chain), then `rules`. It runs before reth's stateful
/// checks, so a sender with non-delegation code gets [`SENDER_WITH_CODE`]
/// too, not reth's own bytecode error.
pub fn stateless_validation(
    rules: Rules,
) -> impl Fn(TransactionOrigin, &N42PooledTransaction) -> Result<(), InvalidPoolTransactionError>
+ Send
+ Sync
+ 'static {
    move |_origin, tx| {
        crate::native_pool::check_upfront_cost(tx)?;
        rules.check(tx)
    }
}

/// The rules of this process, for the paths that skip the pool validator
/// (the trusted ingest). Installed once by the pool builder.
static INSTALLED: RwLock<Option<Rules>> = RwLock::new(None);

/// Installs this process's rules (see [`INSTALLED`]).
pub fn install(rules: Rules) {
    *INSTALLED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(rules);
}

/// The installed rules (none: a native chain's).
pub fn installed() -> Rules {
    INSTALLED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

/// The accounts the chain segment `outcome` leaves with code (a delegation
/// designator included).
pub fn accounts_with_code<R>(outcome: &ExecutionOutcome<R>) -> Vec<Address> {
    outcome
        .bundle_accounts_iter()
        .filter(|(_, account)| {
            account
                .info
                .as_ref()
                .is_some_and(|info| is_code(info.code_hash))
        })
        .map(|(address, _)| address)
        .collect()
}

/// Section 5.1 item 8, eviction: removes the pooled transactions of each of
/// `accounts` (accounts that now have code). Returns how many left.
pub fn evict_senders<P: TransactionPool>(pool: &P, accounts: &[Address]) -> usize {
    let mut evicted = 0;
    for account in accounts {
        if pool.get_transactions_by_sender(*account).is_empty() {
            continue;
        }
        let removed = pool.remove_transactions_by_sender(*account).len();
        evicted += removed;
        info!(target: "n42::pool", %account, removed,
            "profile 1: sender has code now, its pooled transactions leave the pool");
    }
    if evicted > 0 {
        metrics::counter!("n42_pool_evicted_total", "reason" => Profile1Refusal::SenderWithCode.reason())
            .increment(evicted as u64);
    }
    evicted
}

/// How many canonical updates an account that got code is evicted again
/// for: a transaction validated against the state just before the update
/// can enter the pool just after the update's eviction.
const EVICTION_WINDOW: usize = 2;

/// The Profile-1 eviction task: on every canonical-state update, the
/// pooled transactions of the accounts the new blocks leave with code are
/// removed (and again on the next update, [`EVICTION_WINDOW`]).
pub async fn evict_on_canonical_updates<P, N, S>(pool: P, mut notifications: S)
where
    P: TransactionPool,
    N: NodePrimitives,
    S: Stream<Item = CanonStateNotification<N>> + Unpin,
{
    let mut recent: VecDeque<Vec<Address>> = VecDeque::with_capacity(EVICTION_WINDOW);
    while let Some(notification) = notifications.next().await {
        let accounts = accounts_with_code(notification.committed().execution_outcome());
        if recent.len() == EVICTION_WINDOW {
            recent.pop_front();
        }
        recent.push_back(accounts);
        let window: Vec<Address> = recent.iter().flatten().copied().collect();
        evict_senders(&pool, &window);
    }
}

/// `eth_getTransactionCount(address, "pending")`: `state_nonce` (the
/// sender's nonce in the latest canonical state, the state the pool
/// tracks) plus the sender's pooled transactions consecutive from it. Only
/// the sender's own transactions count; an authorization for `address`
/// carried by another sender's pooled transaction does not.
pub fn pending_transaction_count<P: TransactionPool>(
    pool: &P,
    address: Address,
    state_nonce: u64,
) -> Option<u64> {
    match pool.get_highest_consecutive_transaction_by_sender(address, state_nonce) {
        Some(highest) => highest
            .nonce()
            .checked_add(1)
            .map(|next| next.max(state_nonce)),
        None => Some(state_nonce),
    }
}

/// The parameters of `eth_getTransactionCount`: the address and an
/// optional block (absent, `null` and `latest` alike).
fn transaction_count_params(
    params: &jsonrpsee::types::Params<'_>,
) -> Result<(Address, Option<BlockId>), ErrorObjectOwned> {
    let mut sequence = params.sequence();
    let address: Address = sequence.next()?;
    let block: Option<BlockId> = sequence.optional_next()?;
    Ok((address, block))
}

/// An `eth_getTransactionCount` that answers `pending` from the pool
/// ([`pending_transaction_count`]) and every other block from `api`. It
/// replaces reth's method, whose `pending` answer reads the state of the
/// locally built pending block (which executes every pooled transaction,
/// authorization nonce bumps included, and ignores the Profile-1 rule).
pub fn pending_nonce_module<Api>(api: Api) -> RpcModule<()>
where
    Api: EthState + RpcNodeCore + Clone + Send + Sync + 'static,
{
    let mut module = RpcModule::new(());
    module
        .register_async_method("eth_getTransactionCount", move |params, _| {
            let api = api.clone();
            async move {
                let (address, block) = transaction_count_params(&params)?;
                if !block.is_some_and(|block| block.is_pending()) {
                    return EthState::transaction_count(&api, address, block)
                        .await
                        .map_err(Into::<ErrorObjectOwned>::into);
                }
                let state_nonce =
                    EthState::transaction_count(&api, address, Some(BlockId::latest()))
                        .await
                        .map_err(Into::<ErrorObjectOwned>::into)?;
                let state_nonce = u64::try_from(state_nonce).unwrap_or(u64::MAX);
                pending_transaction_count(api.pool(), address, state_nonce)
                    .map(U256::from)
                    .ok_or_else(|| {
                        ErrorObjectOwned::owned(-32000, "nonce has max value", None::<()>)
                    })
            }
        })
        .expect("a fresh module has no eth_getTransactionCount");
    module
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_count_params_take_an_optional_block() {
        use jsonrpsee::types::Params;
        let address = "0x00000000000000000000000000000000000000aa";
        let parse = |raw: String| transaction_count_params(&Params::new(Some(&raw)));
        let (who, block) = parse(format!(r#"["{address}"]"#)).expect("one parameter");
        assert_eq!(who, Address::with_last_byte(0xaa));
        assert_eq!(block, None);
        let (_, block) = parse(format!(r#"["{address}","pending"]"#)).expect("pending");
        assert!(block.is_some_and(|block| block.is_pending()));
        let (_, block) = parse(format!(r#"["{address}",null]"#)).expect("null");
        assert_eq!(block, None);
        let (_, block) = parse(format!(r#"["{address}","0x10"]"#)).expect("a number");
        assert_eq!(block, Some(BlockId::number(16)));
        assert!(parse("[]".to_string()).is_err());
    }

    #[test]
    fn the_refusals_are_not_bad_transactions_and_carry_the_agreed_messages() {
        for (refusal, message) in [
            (
                Profile1Refusal::SelfSponsoredAuthorization,
                "self-sponsored authorization is not includable on Profile 1",
            ),
            (
                Profile1Refusal::LegacyWithoutChainId,
                "legacy transaction without chain id is not includable on Profile 1",
            ),
            (
                Profile1Refusal::SenderWithCode,
                "sender with code or delegation is not includable on Profile 1",
            ),
        ] {
            let error = refusal.into_error();
            assert_eq!(Profile1Refusal::of(&error), Some(refusal));
            assert!(!refusal.is_bad_transaction());
            assert_eq!(error.to_string(), message);
        }
        assert_eq!(
            Profile1Refusal::of(&InvalidPoolTransactionError::Underpriced),
            None
        );
    }
}
