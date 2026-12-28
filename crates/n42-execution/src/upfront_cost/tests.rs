//! Blocks executed through [`N42EvmConfig`] (`BasicBlockExecutor`, the
//! import executor): a transaction whose up-front cost overflows makes the
//! block invalid, for every transaction type (0x50 included) and with the
//! transfer fast path on and off; a cost of exactly `2^256 - 1` still
//! executes. Every type in the factory's registry is guarded.

use super::*;
use crate::{N42EvmConfig, N42EvmFactory};
use alloy_consensus::{
    BlockBody, EMPTY_ROOT_HASH, Header, TxEip1559, TxEip2930, TxEip4844, TxEip7702, TxLegacy,
};
use alloy_eips::{
    eip2718::Decodable2718,
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, address, hex};
use evm2::evm::{AccountInfo, CacheDB, EmptyDB};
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
    crate::restored_slots::insert_request_contracts(&mut db);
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
    let config = N42EvmConfig::with_evm_factory(spec, N42EvmFactory::with_fast_transfers(fast));
    BasicBlockExecutor::new(config, db).execute(&block)
}

fn assert_refused(
    result: Result<BlockExecutionOutput<n42_tx_types::Receipt>, BlockExecutionError>,
    what: &str,
) {
    match result {
        Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. })) => {
            assert!(
                error.to_string().contains("lack of funds"),
                "{what}: {error}"
            );
        }
        Err(other) => panic!("{what}: not an invalid transaction: {other}"),
        Ok(_) => panic!("{what}: the block executed: the up-front cost overflow was not refused"),
    }
}

#[test]
fn the_cost_arithmetic() {
    for kind in KINDS {
        let at_limit = U256::MAX - gas_cost(blobs(kind));
        assert_eq!(
            max_upfront_cost(&tx(kind, at_limit)),
            Some(U256::MAX),
            "{kind:?}"
        );
        assert_eq!(
            max_upfront_cost(&tx(kind, at_limit + U256::from(1))),
            None,
            "{kind:?}"
        );
        assert_eq!(max_upfront_cost(&tx(kind, U256::MAX)), None, "{kind:?}");
        assert_eq!(
            max_upfront_cost(&tx(kind, U256::ZERO)),
            Some(gas_cost(blobs(kind))),
            "{kind:?}"
        );
    }
    // The widest products cannot overflow: u64 gas at a u128 fee is below
    // 2^192.
    let widest = U256::from(u64::MAX) * U256::from(u128::MAX);
    assert!(widest < U256::from(1) << 192);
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
    assert!(upfront_cost_overflows(&tx));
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

/// The transaction of registry type `ty` from [`tx`], for the types this
/// module knows; `None` for any other.
fn kind_of(ty: u8) -> Option<Kind> {
    KINDS.into_iter().find(|kind| *kind as u8 == ty)
}

/// Every type the factory's registry holds, on every spec, with the fast
/// path on and off, is one [`guard_registry`] wraps; and at the newest spec
/// each registered type's handler refuses an overflowing transaction. A
/// type added to the registry without a guard (or dropped from
/// `GUARDED_TYPES`, or re-registered after the guard) fails here.
#[test]
fn every_registered_type_is_guarded() {
    let mut spec = Some(evm2::SpecId::FRONTIER);
    while let Some(current) = spec {
        for fast in [false, true] {
            let registry = N42EvmFactory::with_fast_transfers(fast).n42_tx_registry(current);
            for ty in 0..=u8::MAX {
                if registry.contains(ty) {
                    assert!(
                        GUARDED_TYPES.contains(&ty),
                        "type 0x{ty:02x} is registered on {current:?} (fast={fast}) but not guarded"
                    );
                }
            }
        }
        spec = current.next();
    }
    // Each type registered on the newest spec is guarded in fact: its
    // handler refuses the overflow before evm2's balance check would pass it.
    let spec = Arc::new(
        ChainSpecBuilder::mainnet()
            .chain(Chain::from_id(1))
            .amsterdam_activated()
            .build(),
    );
    for fast in [false, true] {
        let factory = N42EvmFactory::with_fast_transfers(fast);
        let config = N42EvmConfig::with_evm_factory(spec.clone(), factory.clone());
        let header = Header {
            number: 1,
            timestamp: 1_000,
            gas_limit: 30_000_000,
            beneficiary: BENEFICIARY,
            base_fee_per_gas: Some(BASEFEE),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let env = reth_evm::ConfigureEvm::evm_env(&config, &header).expect("env");
        let registry = factory.n42_tx_registry(env.spec);
        for ty in (0..=u8::MAX).filter(|ty| registry.contains(*ty)) {
            let kind = kind_of(ty).unwrap_or_else(|| {
                panic!(
                    "type 0x{ty:02x} is registered: give this test an overflowing transaction of it"
                )
            });
            let mut db = CacheDB::new(EmptyDB::default());
            db.insert_account_info(&SENDER, AccountInfo::empty().with_balance(U256::MAX));
            let mut evm = reth_evm::ConfigureEvm::evm_with_env(&config, db, env.clone());
            let overflow = reth_primitives_traits::Recovered::new_unchecked(
                TxEnvelope::from(tx(kind, U256::MAX)),
                SENDER,
            );
            match reth_evm::Evm::transact(&mut evm, &overflow) {
                Err(error) => assert!(
                    error.to_string().contains("lack of funds"),
                    "type 0x{ty:02x} fast={fast}: {error}"
                ),
                Ok(_) => panic!("type 0x{ty:02x} fast={fast}: the overflow executed: not guarded"),
            }
        }
    }
}

/// A 0x50 (Ed25519) transaction: the EVM runs it as type 2, so the type-2
/// guard refuses an overflowing one; at exactly `2^256 - 1` it executes. The
/// key is generated here.
#[test]
fn an_alt_sig_transaction_at_the_boundary() {
    let seed = alloy_primitives::keccak256(b"n42-26 upfront-cost test key, not a real key");
    let key = ed25519_dalek::SigningKey::from_bytes(&seed.0);
    let alt_sig = |value: U256| {
        n42_tx_types::TxAltSig {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: FEE,
            gas_limit: GAS_LIMIT,
            to: RECIPIENT,
            value,
            input: Bytes::new(),
            access_list: Default::default(),
            alg_type: n42_tx_types::ALG_ED25519,
            pubkey: Bytes::copy_from_slice(key.verifying_key().as_bytes()),
        }
        .sign_ed25519(&key)
    };
    let at_limit = U256::MAX - gas_cost(0);
    for (i, (value, valid)) in [
        (U256::MAX, false),
        (at_limit + U256::from(1), false),
        (at_limit, true),
    ]
    .into_iter()
    .enumerate()
    {
        let signed = alt_sig(value);
        let sender = signed.verify().expect("signed by its key");
        assert_eq!(sender, signed.tx().sender());
        let envelope = N42TxEnvelope::AltSig(signed);
        assert_eq!(
            alloy_consensus::Typed2718::ty(&envelope),
            n42_tx_types::ALT_SIG_TX_TYPE_ID
        );
        // The pool's view (the envelope) and the EVM's (type 2) agree.
        let evm_tx = n42_tx_types::execution::evm_tx_of(&envelope);
        assert_eq!(alloy_consensus::Typed2718::ty(&evm_tx), 2);
        assert_eq!(max_upfront_cost(&envelope), max_upfront_cost(&evm_tx));
        assert_eq!(
            max_upfront_cost(&envelope).is_some(),
            valid,
            "value {value}"
        );
        for fast in [false, true] {
            let result = execute(
                chain(1),
                fast,
                sender,
                U256::MAX,
                vec![envelope.clone()],
                0x50 + 2 * i as u8 + u8::from(fast),
            );
            if valid {
                let output = result.unwrap_or_else(|error| panic!("fast={fast}: {error}"));
                assert!(output.receipts[0].success, "fast={fast}");
                assert_eq!(
                    output.state.state[&RECIPIENT]
                        .info
                        .as_ref()
                        .unwrap()
                        .balance,
                    value
                );
            } else {
                assert_refused(result, &format!("0x50 value {value} fast={fast}"));
            }
        }
    }
}
