//! Transactions whose logs make their block invalid under EIP-6110. The
//! executor decodes the deposit contract's logs only at the end of a block,
//! and its error names no transaction; the builders ask here before they
//! commit a transaction, leave a refused one out, and don't run it again.

use alloy_primitives::{Address, B256, Log};
use evm2::block::ethereum::execution::{
    BlockExecutionContext, BlockSystemCalls, block_requests_from_receipts,
};
use reth_chainspec::EthChainSpec;
use reth_transaction_pool::TransactionPool;
use std::{
    collections::VecDeque,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// The contract whose logs a block reads as deposit requests; `None` before
/// Prague. `spec` is the one the block's environment runs, as in the
/// executor: the native rules raise it above the chain spec's.
pub(crate) fn contract<C: EthChainSpec + ?Sized>(
    chain: &C,
    spec: impl Into<evm2::SpecId>,
) -> Option<Address> {
    spec.into().enables(evm2::SpecId::PRAGUE).then(|| {
        chain.deposit_contract().map_or(
            alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
            |contract| contract.address,
        )
    })
}

/// Whether the executor refuses a block that holds `logs`, a transaction's:
/// its own decoder says so, over one receipt with these logs.
pub(crate) fn refused(contract: Option<Address>, logs: &[Log]) -> bool {
    let Some(contract) = contract else {
        return false;
    };
    if !logs.iter().any(|log| log.address == contract) {
        return false;
    }
    let receipt = n42_tx_types::Receipt {
        success: true,
        logs: logs.to_vec(),
        ..Default::default()
    };
    let context = BlockExecutionContext {
        // Without them the decoder looks at nothing; their values are not read.
        system_calls: Some(BlockSystemCalls {
            parent_hash: B256::ZERO,
            parent_beacon_block_root: None,
        }),
        deposit_contract_address: Some(contract),
        ..Default::default()
    };
    block_requests_from_receipts(evm2::SpecId::PRAGUE, context, &[receipt]).is_err()
}

/// How many left-out transactions are remembered; the oldest goes first.
const KEPT: usize = 1_024;

static LEFT_OUT: Mutex<VecDeque<B256>> = Mutex::new(VecDeque::new());
/// Whether anything was ever left out: the builders ask for every
/// transaction, and take no lock while nothing was.
static ANY: AtomicBool = AtomicBool::new(false);

/// Drops a refused transaction from the pool and remembers it, so that it
/// isn't run in every build when it comes back.
pub(crate) fn leave_out(pool: &impl TransactionPool, hash: B256) {
    tracing::warn!(target: "n42::payload", tx = %hash, "a transaction with a malformed deposit log is left out and dropped");
    metrics::counter!("n42_builder_malformed_deposit_log_total").increment(1);
    {
        let mut kept = LEFT_OUT.lock().unwrap_or_else(PoisonError::into_inner);
        if !kept.contains(&hash) {
            if kept.len() == KEPT {
                kept.pop_front();
            }
            kept.push_back(hash);
        }
        ANY.store(true, Ordering::Release);
    }
    pool.remove_transactions(vec![hash]);
}

/// Whether an earlier build left `hash` out.
pub(crate) fn was_left_out(hash: &B256) -> bool {
    ANY.load(Ordering::Acquire)
        && LEFT_OUT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(hash)
}
