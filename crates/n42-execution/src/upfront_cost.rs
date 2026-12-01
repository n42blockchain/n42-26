//! A transaction whose up-front cost overflows 256 bits is invalid.
//!
//! The up-front cost is what the sender must hold before a transaction runs:
//! `gas_limit * max_fee_per_gas + value`, plus
//! `blob_count * DATA_GAS_PER_BLOB * max_fee_per_blob_gas` for a blob
//! transaction (`max_fee_per_gas` is the gas price of a legacy or EIP-2930
//! transaction). geth (`buyGas`), revm (`OverflowPaymentInTransaction`) and
//! gov5 refuse a transaction when that sum exceeds `2^256 - 1`.
//!
//! The vendored evm2 (`vendor/dependency-repairs/evm2-66687c18`,
//! `src/ethereum/{legacy,eip2930,eip1559,eip4844,eip7702}.rs`) adds the value
//! with `saturating_add`, so a sender holding `2^256 - 1` passes its balance
//! check with any value: a block the other clients refuse would execute here.
//! The coordinator's ruling: an overflowing up-front cost makes the
//! transaction invalid, on every chain and every fork.
//!
//! evm2 is not changed. [`guard_registry`] wraps every handler of the
//! transaction registry [`crate::N42EvmFactory`] hands to each EVM it builds,
//! so every execution path (block import, the builders, the parallel and
//! deferred imports, the mobile verifier, `eth_call`) checks the sum before
//! evm2's own validation runs. The refusal is evm2's
//! [`HandlerError::InsufficientFunds`]: reth maps it to
//! `BlockValidationError::InvalidTx`, which makes an imported block invalid and
//! makes a builder skip the transaction, and the RPC maps it to geth's
//! "insufficient funds" error, the class geth reports the overflow in.
//!
//! The pool refuses the same transactions at admission with
//! [`max_upfront_cost`] (`n42-node`'s pool builder and its trusted ingest).
//!
//! Field widths: `gas_limit` is a `u64` and every fee is a `u128`, so
//! `gas_limit * max_fee_per_gas < 2^192`, and with at most `2^64` blobs of
//! `2^17` gas the blob cost is below `2^209`. Neither product nor their sum can
//! overflow 256 bits; only the value can. The arithmetic is checked
//! throughout all the same.

use alloy_consensus::Transaction;
use alloy_eips::eip4844::DATA_GAS_PER_BLOB;
use alloy_primitives::U256;
use evm2::{
    EvmTypes, TxResult,
    ethereum::TxEnvelope,
    registry::{AnyTxHandler, HandlerError, HandlerResult, TxHandler, TxRegistry, TxRequest},
};

/// The transaction types whose handlers [`guard_registry`] wraps: every type
/// evm2's Ethereum registry knows. A 0x50 transaction executes as type 2.
const GUARDED_TYPES: [u8; 5] = [0, 1, 2, 3, 4];

/// `gas_limit * max_fee_per_gas + value` (+ the maximum blob cost), or `None`
/// when the sum does not fit in 256 bits.
pub fn max_upfront_cost<T: Transaction + ?Sized>(tx: &T) -> Option<U256> {
    let gas_cost = U256::from(tx.gas_limit()).checked_mul(U256::from(tx.max_fee_per_gas()))?;
    let blob_count = tx.blob_versioned_hashes().map_or(0, <[_]>::len);
    let blob_cost = if blob_count == 0 {
        U256::ZERO
    } else {
        U256::from(blob_count)
            .checked_mul(U256::from(DATA_GAS_PER_BLOB))?
            .checked_mul(U256::from(tx.max_fee_per_blob_gas().unwrap_or_default()))?
    };
    gas_cost.checked_add(blob_cost)?.checked_add(tx.value())
}

/// Whether `tx`'s up-front cost exceeds `2^256 - 1`.
pub fn upfront_cost_overflows<T: Transaction + ?Sized>(tx: &T) -> bool {
    max_upfront_cost(tx).is_none()
}

/// `base` with every transaction handler preceded by the up-front cost check.
pub fn guard_registry<T: EvmTypes<Tx = TxEnvelope>>(
    base: TxRegistry<T, TxResult<T>>,
) -> TxRegistry<T, TxResult<T>> {
    let mut registry = base.clone();
    for ty in GUARDED_TYPES {
        if let Some(inner) = base.get_by_type(ty) {
            registry.register(ty, whole_envelope, UpfrontCostGuard { inner });
        }
    }
    registry
}

/// The registry's extractor for a handler that reads the whole envelope.
fn whole_envelope(envelope: &TxEnvelope) -> Option<&TxEnvelope> {
    Some(envelope)
}

/// A registered handler behind the up-front cost check.
struct UpfrontCostGuard<T: EvmTypes> {
    inner: AnyTxHandler<T, TxResult<T>>,
}

impl<T: EvmTypes<Tx = TxEnvelope>> UpfrontCostGuard<T> {
    /// evm2's insufficient-funds refusal when the cost overflows: no balance
    /// covers it.
    fn check(req: &mut TxRequest<'_, '_, T, TxEnvelope>) -> HandlerResult<()> {
        if !upfront_cost_overflows(req.envelope) {
            return Ok(());
        }
        let balance = req.host.state_mut().account(&req.tx.signer())?.balance();
        Err(HandlerError::InsufficientFunds {
            fee: U256::MAX,
            balance,
        })
    }
}

impl<T: EvmTypes<Tx = TxEnvelope>> TxHandler<T, TxEnvelope, TxResult<T>> for UpfrontCostGuard<T> {
    fn validate(&self, mut req: TxRequest<'_, '_, T, TxEnvelope>) -> HandlerResult<()> {
        Self::check(&mut req)?;
        self.inner.validate(req.tx, req.host)
    }

    fn execute(&self, mut req: TxRequest<'_, '_, T, TxEnvelope>) -> HandlerResult<TxResult<T>> {
        Self::check(&mut req)?;
        self.inner.execute(req.tx, req.host)
    }
}

#[cfg(test)]
mod tests;
