//! Profile 1 pool admission of EIP-7702 transactions, and the `pending`
//! transaction count.
//!
//! Normative text: n42-rs `docs/P1_INCLUDABILITY_DRAFT.md` section 5.1
//! ("Pool admission of a self-sponsored authorization", round 6; ruling
//! n42-b2, 2026-12-06).
//!
//! - **Admission.** On Profile 1 the pool refuses a type-4 transaction one of
//!   whose authorization tuples recovers (EIP-7702's bounds,
//!   [`recover_authority`]) to the transaction's own sender: stage 3
//!   `authority_is_sender` refuses every block that carries it, so it could
//!   never be included. The check is the pool validator's additional
//!   stateless check ([`crate::pool::N42PoolBuilder`]), so it covers every
//!   path into the pool: local RPC, network import and transaction forward
//!   (both through [`crate::tx_bridge`]), re-injection after a reorg (reth
//!   `maintain.rs`, `add_external_transactions`) and the reload of the local
//!   transactions backup at start-up (reth `maintain.rs`,
//!   `load_and_reinsert_transactions`). The trusted ingest, which skips the
//!   validator, applies it too ([`crate::ingest`]). The pool is in memory: the
//!   backup file is the only state it carries across a restart, so the
//!   reload is also the eviction of such transactions pooled by an older
//!   binary.
//! - The cross-transaction case (an authority that sends another
//!   transaction) is not refused here: both are admitted and the builder
//!   includes one and defers the other.
//! - **Pending count.** `eth_getTransactionCount(address, "pending")` is the
//!   sender's nonce in the latest canonical state plus its consecutive pooled
//!   transactions ([`pending_transaction_count`]), never the state of reth's
//!   locally built pending block, which executes pooled authorizations and
//!   so counts their nonce bumps ([`pending_nonce_module`]).

use crate::native_pool::N42PooledTransaction;
use alloy_consensus::Transaction as _;
use alloy_eips::eip7702::SignedAuthorization;
use alloy_primitives::{Address, U256};
use alloy_rpc_types_eth::BlockId;
use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
use n42_consensus_service::deferred_check::recover_authority;
use reth_rpc_eth_api::{RpcNodeCore, helpers::EthState};
use reth_transaction_pool::{
    PoolTransaction, TransactionOrigin, TransactionPool,
    error::{InvalidPoolTransactionError, PoolTransactionError},
};
use std::sync::atomic::{AtomicBool, Ordering};

/// The JSON-RPC error message (code -32000) of a refused self-sponsored
/// authorization, byte-identical in all three clients (section 5.1).
pub const SELF_SPONSORED_AUTHORIZATION: &str =
    "self-sponsored authorization is not includable on Profile 1";

/// The pool's refusal of a self-sponsored authorization on Profile 1.
///
/// Not a bad transaction: its signature and form are valid, only the
/// Profile-1 block rule makes it unincludable, so a peer that relays it is
/// not penalised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", SELF_SPONSORED_AUTHORIZATION)]
pub struct SelfSponsoredAuthorization;

impl PoolTransactionError for SelfSponsoredAuthorization {
    fn is_bad_transaction(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SelfSponsoredAuthorization {
    /// Whether `error` is this refusal.
    pub fn is(error: &InvalidPoolTransactionError) -> bool {
        matches!(error, InvalidPoolTransactionError::Other(other)
            if other.as_any().downcast_ref::<Self>().is_some())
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

/// The admission rule for one pool transaction (a no-op unless `profile1`).
pub fn check_self_sponsored(
    profile1: bool,
    tx: &N42PooledTransaction,
) -> Result<(), InvalidPoolTransactionError> {
    if !profile1 {
        return Ok(());
    }
    match tx.authorization_list() {
        Some(list) if is_self_sponsored(tx.sender(), list) => Err(
            InvalidPoolTransactionError::Other(Box::new(SelfSponsoredAuthorization)),
        ),
        _ => Ok(()),
    }
}

/// The pool validator's additional stateless check: the up-front cost
/// overflow (every chain) and, on Profile 1, the self-sponsored
/// authorization.
pub fn stateless_validation(
    profile1: bool,
) -> impl Fn(TransactionOrigin, &N42PooledTransaction) -> Result<(), InvalidPoolTransactionError>
+ Send
+ Sync
+ 'static {
    move |_origin, tx| {
        crate::native_pool::check_upfront_cost(tx)?;
        check_self_sponsored(profile1, tx)
    }
}

/// Whether this process enforces the Profile-1 admission rule on the paths
/// that skip the pool validator (the trusted ingest). Set once by the pool
/// builder from the genesis.
static ENFORCED: AtomicBool = AtomicBool::new(false);

/// Records whether the chain is Profile 1 (see [`ENFORCED`]).
pub fn set_enforced(profile1: bool) {
    ENFORCED.store(profile1, Ordering::Relaxed);
}

/// Whether the admission rule applies in this process.
pub fn enforced() -> bool {
    ENFORCED.load(Ordering::Relaxed)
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
        .register_async_method("eth_getTransactionCount", move |params, _, _| {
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
    fn the_refusal_is_not_a_bad_transaction_and_carries_the_agreed_message() {
        let error = InvalidPoolTransactionError::Other(Box::new(SelfSponsoredAuthorization));
        assert!(SelfSponsoredAuthorization::is(&error));
        assert!(!SelfSponsoredAuthorization.is_bad_transaction());
        assert_eq!(
            error.to_string(),
            "self-sponsored authorization is not includable on Profile 1"
        );
        assert!(!SelfSponsoredAuthorization::is(
            &InvalidPoolTransactionError::Underpriced
        ));
    }
}
