//! The vendored evm2 repair (n42-rs 645b174a4): a transaction whose
//! up-front cost (`gas_limit * max_fee_per_gas + value`, plus the blob cost)
//! overflows 256 bits is invalid, refused with evm2's
//! `HandlerError::OverflowPaymentInTransaction` ("overflow payment in
//! transaction"), which the block executor classes as `InvalidTx`.
//!
//! Blocks executed through [`N42EvmConfig`] (`BasicBlockExecutor`, the
//! import executor), with the transfer fast path on and off: every
//! transaction type with an overflowing cost makes the block invalid; a cost
//! of exactly `2^256 - 1` still executes. Nothing here depends on n42-26's
//! registry guard (`n42_execution::upfront_cost`, PR #102): the factory is
//! built without it, so this exercises evm2 itself.

use alloy_consensus::{
    BlockBody, EMPTY_ROOT_HASH, Header, Transaction as _, TxEip1559, TxEip2930, TxEip4844,
    TxEip7702, TxLegacy,
};
use alloy_eips::{
    eip2718::Decodable2718,
    eip4844::DATA_GAS_PER_BLOB,
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, address, hex};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::{Chain, ChainSpec, ChainSpecBuilder};
use reth_ethereum_primitives::{Transaction as EthTransaction, TransactionSigned};
use reth_evm::{
    BlockExecutionError, BlockValidationError,
    execute::{BasicBlockExecutor, BlockExecutionOutput, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use std::sync::Arc;

const SENDER: Address = Address::repeat_byte(0x5E);
const RECIPIENT: Address = Address::repeat_byte(0x77);
const BENEFICIARY: Address = Address::repeat_byte(0xBE);
const BASEFEE: u64 = 7;
const GAS_LIMIT: u64 = 100_000;
const FEE: u128 = 10;
const BLOB_FEE: u128 = 3;

fn chain(chain_id: u64) -> Arc<ChainSpec> {
    Arc::new(
        ChainSpecBuilder::mainnet()
            .chain(Chain::from_id(chain_id))
            .prague_activated()
            .build(),
    )
}

/// The largest gas cost of the test transactions: their cost with a value of
/// zero.
fn gas_cost(blobs: usize) -> U256 {
    U256::from(GAS_LIMIT) * U256::from(FEE)
        + U256::from(blobs) * U256::from(DATA_GAS_PER_BLOB) * U256::from(BLOB_FEE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Legacy,
    Eip2930,
    Eip1559,
    Eip4844,
    Eip7702,
}

const KINDS: [Kind; 5] = [
    Kind::Legacy,
    Kind::Eip2930,
    Kind::Eip1559,
    Kind::Eip4844,
    Kind::Eip7702,
];

fn tx(kind: Kind, value: U256) -> N42TxEnvelope {
    let chain_id = 1;
    let tx = match kind {
        Kind::Legacy => EthTransaction::Legacy(TxLegacy {
            chain_id: Some(chain_id),
            nonce: 0,
            gas_price: FEE,
            gas_limit: GAS_LIMIT,
            to: TxKind::Call(RECIPIENT),
            value,
            input: Bytes::new(),
        }),
        Kind::Eip2930 => EthTransaction::Eip2930(TxEip2930 {
            chain_id,
            nonce: 0,
            gas_price: FEE,
            gas_limit: GAS_LIMIT,
            to: TxKind::Call(RECIPIENT),
            value,
            access_list: Default::default(),
            input: Bytes::new(),
        }),
        Kind::Eip1559 => EthTransaction::Eip1559(TxEip1559 {
            chain_id,
            nonce: 0,
            gas_limit: GAS_LIMIT,
            max_fee_per_gas: FEE,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(RECIPIENT),
            value,
            access_list: Default::default(),
            input: Bytes::new(),
        }),
        Kind::Eip4844 => EthTransaction::Eip4844(TxEip4844 {
            chain_id,
            nonce: 0,
            gas_limit: GAS_LIMIT,
            max_fee_per_gas: FEE,
            max_priority_fee_per_gas: 1,
            to: RECIPIENT,
            value,
            access_list: Default::default(),
            blob_versioned_hashes: vec![B256::repeat_byte(1)],
            max_fee_per_blob_gas: BLOB_FEE,
            input: Bytes::new(),
        }),
        Kind::Eip7702 => EthTransaction::Eip7702(TxEip7702 {
            chain_id,
            nonce: 0,
            gas_limit: GAS_LIMIT,
            max_fee_per_gas: FEE,
            max_priority_fee_per_gas: 1,
            to: RECIPIENT,
            value,
            access_list: Default::default(),
            // Its signature recovers no authority: the authorization is
            // skipped, the transaction stays valid.
            authorization_list: vec![SignedAuthorization::new_unchecked(
                Authorization {
                    chain_id: U256::from(chain_id),
                    address: RECIPIENT,
                    nonce: 0,
                },
                0,
                U256::from(1),
                U256::from(1),
            )],
            input: Bytes::new(),
        }),
    };
    TransactionSigned::new_unhashed(tx, Signature::test_signature()).into()
}

fn blobs(kind: Kind) -> usize {
    usize::from(kind == Kind::Eip4844)
}

/// Executes one block of `txs` from `sender` (balance `balance`) through
/// the import executor.
fn execute(
    spec: Arc<ChainSpec>,
    fast: bool,
    sender: Address,
    balance: U256,
    txs: Vec<N42TxEnvelope>,
    seed: u8,
) -> Result<BlockExecutionOutput<n42_tx_types::Receipt>, BlockExecutionError> {
    let mut db = CacheDB::new(EmptyDB::default());
    db.insert_account_info(&sender, AccountInfo::empty().with_balance(balance));
    // Prague's request contracts must have code; here it returns nothing.
    for address in [
        alloy_eips::eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
        alloy_eips::eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    ] {
        let code = Bytecode::new_raw(Bytes::from_static(&[0x00]));
        db.insert_account_info(&address, AccountInfo::empty().with_code(code));
    }
    let senders = vec![sender; txs.len()];
    let block = RecoveredBlock::new_unhashed(
        Block {
            header: Header {
                number: 1,
                // Distinct per block: the restored-slot registry is process-wide.
                parent_hash: B256::repeat_byte(seed),
                timestamp: 1_000,
                gas_limit: 30_000_000,
                beneficiary: BENEFICIARY,
                base_fee_per_gas: Some(BASEFEE),
                mix_hash: B256::repeat_byte(0x67),
                excess_blob_gas: Some(0),
                blob_gas_used: Some(0),
                parent_beacon_block_root: Some(B256::ZERO),
                withdrawals_root: Some(EMPTY_ROOT_HASH),
                ..Default::default()
            },
            body: BlockBody {
                transactions: txs,
                withdrawals: Some(Default::default()),
                ..Default::default()
            },
        },
        senders,
    );
    // Without #102's registry guard, which would refuse first: this file
    // exercises evm2's own repair.
    let factory = N42EvmFactory::with_fast_transfers(fast).without_upfront_cost_guard();
    let config = N42EvmConfig::with_evm_factory(spec, factory);
    BasicBlockExecutor::new(config, db).execute(&block)
}

fn assert_refused(
    result: Result<BlockExecutionOutput<n42_tx_types::Receipt>, BlockExecutionError>,
    what: &str,
) {
    match result {
        Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. })) => {
            assert!(
                error.to_string().contains("overflow payment"),
                "{what}: {error}"
            );
        }
        Err(other) => panic!("{what}: not an invalid transaction: {other}"),
        Ok(_) => panic!("{what}: the block executed: the up-front cost overflow was not refused"),
    }
}

#[test]
fn the_field_widths_cannot_overflow_the_gas_cost() {
    // u64 gas at a u128 fee is below 2^192, and the blob cost below 2^209:
    // only the value can take the sum past 2^256 - 1.
    let widest = U256::from(u64::MAX) * U256::from(u128::MAX);
    assert!(widest < U256::from(1) << 192);
    for kind in KINDS {
        let at_limit = U256::MAX - gas_cost(blobs(kind));
        assert_eq!(at_limit + gas_cost(blobs(kind)), U256::MAX, "{kind:?}");
    }
}

#[test]
fn every_type_with_an_overflowing_cost_makes_the_block_invalid() {
    for (i, kind) in KINDS.into_iter().enumerate() {
        for fast in [false, true] {
            let result = execute(
                chain(1),
                fast,
                SENDER,
                U256::MAX,
                vec![tx(kind, U256::MAX)],
                0x10 + i as u8,
            );
            assert_refused(result, &format!("{kind:?} fast={fast}"));
        }
    }
}

#[test]
fn a_blob_cost_that_tips_the_sum_over_makes_the_block_invalid() {
    // Gas and value alone come to exactly 2^256 - 1; the blob's cost is
    // what overflows.
    let value = U256::MAX - gas_cost(0);
    assert_refused(
        execute(
            chain(1),
            false,
            SENDER,
            U256::MAX,
            vec![tx(Kind::Eip4844, value)],
            0x20,
        ),
        "blob cost",
    );
}

#[test]
fn a_cost_of_exactly_the_maximum_still_executes() {
    for (i, kind) in KINDS.into_iter().enumerate() {
        for fast in [false, true] {
            let value = U256::MAX - gas_cost(blobs(kind));
            let output = execute(
                chain(1),
                fast,
                SENDER,
                U256::MAX,
                vec![tx(kind, value)],
                0x30 + i as u8,
            )
            .unwrap_or_else(|error| panic!("{kind:?} fast={fast}: {error}"));
            assert!(output.receipts[0].success, "{kind:?} fast={fast}");
            assert_eq!(
                output.state.state[&RECIPIENT]
                    .info
                    .as_ref()
                    .unwrap()
                    .balance,
                value
            );
        }
    }
}

#[test]
fn a_wrong_chain_id_is_named_before_an_empty_authorization_list() {
    for (chain_id, reason) in [(2, "chain"), (1, "authorization list")] {
        let tx = EthTransaction::Eip7702(TxEip7702 {
            chain_id,
            gas_limit: GAS_LIMIT,
            max_fee_per_gas: FEE,
            to: RECIPIENT,
            ..Default::default()
        });
        let tx = TransactionSigned::new_unhashed(tx, Signature::test_signature()).into();
        match execute(chain(1), false, SENDER, U256::MAX, vec![tx], 0x50) {
            Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                error, ..
            })) => {
                assert!(error.to_string().contains(reason), "{chain_id}: {error}");
            }
            other => panic!("{chain_id}: not refused as an invalid transaction: {other:?}"),
        }
    }
}

/// n42-rs `crates/n42/engine-types/testdata/p1_includability_vectors.json`
/// (origin/main b24284521), vector `refuse_balance_value_overflow`: a type-2
/// transfer of `2^256 - 1` at a fee cap of 2 gwei, 21,000 gas, from a sender
/// holding `2^256 - 1`, chain 1144. Expected: refuse, check `balance`.
const VECTOR_TX: &str = "02f88c82047880843b9aca00847735940082520894fa664da53704ab59def807fe605f2fe6fbf001d3a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80c001a0fcda0867ba330be6c6d8328cdce9ae5e577ca2a3154f706f40d8a651039911b1a07aa43e08623b1493474b6a6d63dce4b1759c43e85f1a88a20a4bf7c1de3c88c0";
const VECTOR_SENDER: Address = address!("dECbF93e39B95f6131966E2E930E7eCAE5002876");

#[test]
fn n42_rs_vector_refuse_balance_value_overflow() {
    let tx = N42TxEnvelope::decode_2718(&mut hex::decode(VECTOR_TX).unwrap().as_slice()).unwrap();
    assert_eq!(tx.try_recover().unwrap(), VECTOR_SENDER);
    assert_eq!(tx.value(), U256::MAX);
    for fast in [false, true] {
        let result = execute(
            chain(1144),
            fast,
            VECTOR_SENDER,
            U256::MAX,
            vec![tx.clone()],
            0x40,
        );
        assert_refused(result, &format!("vector fast={fast}"));
    }
}
