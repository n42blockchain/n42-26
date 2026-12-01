//! Slots a constructor stores belong to the QMDB write set (n42-58's check
//! after gov5's replay-v2 bug, 2026-11-30: a creation transaction's
//! constructor-stored slots were dropped from gov5's QMDB write set).
//!
//! One Profile-1 block, executed by this node's engine
//! (`n42_execution::N42EvmConfig`: TrackingExecutor over reth's and evm2's
//! block executors), its bundle turned into QMDB operations exactly as the
//! root job does (`gov5_block_operations`), applied to the split tree:
//!
//! 0. a creation transaction deploys C, whose constructor stores slot 0 = 1
//!    and slot 1 = 2;
//! 1. a call writes C's slot 0 = 7 (created, written, written again);
//! 2. a call writes C's slot 2 = 9 (a new slot after the creation);
//! 3. a creation transaction deploys a factory F;
//! 4. a call to F creates D with the CREATE opcode (D's constructor stores
//!    slot 0 = 1 and slot 1 = 2, inside a call, not a creation transaction);
//! 5. a call writes D's slot 0 = 5;
//! 6. a call clears D's slot 1 (stored by the constructor, then zeroed in the
//!    same block: no leaf, since it was absent before the block).
//!
//! Expected leaves after the block: C {0: 7, 1: 2, 2: 9}, D {0: 5}, and the
//! account leaves of C, F and D with their runtime code hashes; the applied
//! tree's root equals a fresh rebuild from the post-state. A mutation test
//! shows the check catches gov5's bug.

use alloy_consensus::{BlockBody, Header, TxLegacy};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use evm2::evm::{AccountInfo, CacheDB, EmptyDB};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_node::qmdb_state::{gov5_block_operations, profile1_write_rules_at};
use n42_twig_core::qmdb_compat::QmdbOperation;
use n42_twig_core::qmdb_compat::{encode_gov5_account_value, gov5_account_key, gov5_storage_key};
use n42_twig_core::qmdb_leaf_tree::QmdbLeafTree;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_ethereum_primitives::Transaction;
use reth_evm::{BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm};
use reth_primitives_traits::RecoveredBlock;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_trie_common::bundle_state::BundleState;
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// `SSTORE(calldata[0..32], calldata[32..64])`.
const RUNTIME: [u8; 8] = [0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00];

/// Constructor: `SSTORE(0, 1)`, `SSTORE(1, 2)`, then return [`RUNTIME`].
fn child_initcode() -> Bytes {
    let mut code = vec![
        0x60, 0x01, 0x60, 0x00, 0x55, // SSTORE(0, 1)
        0x60, 0x02, 0x60, 0x01, 0x55, // SSTORE(1, 2)
        0x60, 0x08, 0x60, 0x16, 0x60, 0x00, 0x39, // CODECOPY(0, 22, 8)
        0x60, 0x08, 0x60, 0x00, 0xf3, // RETURN(0, 8)
    ];
    assert_eq!(code.len(), 0x16);
    code.extend_from_slice(&RUNTIME);
    code.into()
}

/// Factory runtime: copy the calldata to memory and `CREATE` it.
const FACTORY_RUNTIME: [u8; 13] = [
    0x36, 0x60, 0x00, 0x60, 0x00, 0x37, // CALLDATACOPY(0, 0, size)
    0x36, 0x60, 0x00, 0x60, 0x00, 0xf0, // CREATE(0, 0, size)
    0x00,
];

fn factory_initcode() -> Bytes {
    let mut code = vec![
        0x60, 0x0d, 0x60, 0x0c, 0x60, 0x00, 0x39, // CODECOPY(0, 12, 13)
        0x60, 0x0d, 0x60, 0x00, 0xf3, // RETURN(0, 13)
    ];
    assert_eq!(code.len(), 0x0c);
    code.extend_from_slice(&FACTORY_RUNTIME);
    code.into()
}

fn word(value: u64) -> [u8; 32] {
    U256::from(value).to_be_bytes()
}

fn store(slot: u64, value: u64) -> Bytes {
    [word(slot), word(value)].concat().into()
}

/// gov5's Profile-1 `config` and block environment from replay sample R1
/// (chain 94, every fork from zero, Amsterdam execution on).
fn sample() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/replay-status0/R1.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn u64_of(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| {
        u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    })
}

fn b256(value: &Value) -> B256 {
    value.as_str().unwrap().parse().unwrap()
}

fn execute() -> Executed {
    let sample = sample();
    let env = &sample["env"];
    let config = &sample["config"];
    let base_fee: u64 = U256::from_str_radix(
        env["baseFee"].as_str().unwrap().trim_start_matches("0x"),
        16,
    )
    .unwrap()
    .to();
    let genesis = serde_json::json!({
        "config": config,
        "nonce": "0x0",
        "timestamp": "0x0",
        "extraData": "0x",
        "gasLimit": format!("{:#x}", u64_of(&config["hotstuff"]["gasLimit"])),
        "difficulty": "0x0",
        "mixHash": B256::ZERO,
        "coinbase": Address::ZERO,
        "baseFeePerGas": format!("{base_fee:#x}"),
        "alloc": {},
    });
    let (spec, _, _) = profile1_chain_spec(&genesis).expect("a Profile-1 genesis");
    let spec = Arc::new(spec);
    let chain_id = spec.chain.id();
    let timestamp = u64_of(&env["timestamp"]);
    assert!(
        profile1_write_rules_at(&*spec, timestamp),
        "Profile-1 write rules"
    );

    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes([0x42; 32]).unwrap());
    let sender = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    let tx = |nonce: u64, to: TxKind, input: Bytes| -> N42TxEnvelope {
        sign_tx_with_key_pair(
            key,
            Transaction::Legacy(TxLegacy {
                chain_id: Some(chain_id),
                nonce,
                gas_price: u128::from(base_fee) * 2,
                gas_limit: 1_000_000,
                to,
                value: U256::ZERO,
                input,
            }),
        )
        .into()
    };
    let c = sender.create(0);
    let f = sender.create(3);
    let d = f.create(1);
    let transactions = vec![
        tx(0, TxKind::Create, child_initcode()),
        tx(1, TxKind::Call(c), store(0, 7)),
        tx(2, TxKind::Call(c), store(2, 9)),
        tx(3, TxKind::Create, factory_initcode()),
        tx(4, TxKind::Call(f), child_initcode()),
        tx(5, TxKind::Call(d), store(0, 5)),
        tx(6, TxKind::Call(d), store(1, 0)),
    ];
    let header = Header {
        number: u64_of(&env["number"]),
        timestamp,
        parent_hash: b256(&env["parentHash"]),
        beneficiary: env["coinbase"].as_str().unwrap().parse().unwrap(),
        gas_limit: u64_of(&env["gasLimit"]),
        base_fee_per_gas: Some(base_fee),
        parent_beacon_block_root: Some(b256(&env["parentBeaconRoot"])),
        mix_hash: b256(&env["prevRandao"]),
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(u64_of(&env["slotNumber"])),
        ..Default::default()
    };
    let senders = vec![sender; transactions.len()];
    let block = RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: Some(Vec::new().into()),
            },
        },
        senders,
    );

    let mut db = CacheDB::new(EmptyDB::default());
    db.insert_account_info(
        &sender,
        AccountInfo {
            balance: U256::from(10u128.pow(21)),
            ..Default::default()
        },
    );
    let evm_config = N42EvmConfig::new(spec.clone());
    let evm_env = evm_config.evm_env(block.header()).expect("env");
    let evm = evm_config
        .block_executor_factory()
        .evm_with_database(db, evm_env);
    let ctx = evm_config
        .context_for_block(block.sealed_block())
        .expect("ctx");
    let mut executor = evm_config
        .block_executor_factory()
        .create_executor(evm, ctx);
    for (index, tx) in block.transactions_recovered().enumerate() {
        executor
            .execute_transaction_with_commit_condition(tx, |_, _| CommitChanges::Yes)
            .unwrap_or_else(|e| panic!("tx {index}: {e}"));
        assert!(
            executor.receipts().last().unwrap().success,
            "tx {index} succeeded"
        );
    }
    let bundle = executor.into_state();
    Executed {
        bundle,
        spec,
        timestamp,
        c,
        d,
        f,
    }
}

struct Executed {
    bundle: BundleState,
    spec: Arc<ChainSpec>,
    timestamp: u64,
    c: Address,
    d: Address,
    f: Address,
}

/// Every check on the write set of `bundle`; the first that fails, as text.
fn check(run: &Executed, bundle: &BundleState) -> Result<(), String> {
    let (c, d, f) = (run.c, run.d, run.f);
    let operations = gov5_block_operations(bundle, &[], &*run.spec, run.timestamp);
    let value_of = |key: [u8; 32]| -> Result<Option<Option<Vec<u8>>>, String> {
        let matching: Vec<_> = operations.iter().filter(|op| op.key == key).collect();
        if matching.len() > 1 {
            return Err("duplicate op".into());
        }
        Ok(matching.first().map(|op| op.value.clone()))
    };
    let slot = |who: Address, slot: u64| gov5_storage_key(&who.into_array(), &word(slot));
    let leaf = |value: u64| Some(Some(word(value).to_vec()));
    let expect = |what: &str, got: Option<Option<Vec<u8>>>, want: Option<Option<Vec<u8>>>| {
        if got == want {
            Ok(())
        } else {
            Err(format!("{what}: got {got:?}, want {want:?}"))
        }
    };

    // C: constructor slots, rewritten and new.
    expect(
        "C slot 0 (constructor 1, then 7)",
        value_of(slot(c, 0))?,
        leaf(7),
    )?;
    expect(
        "C slot 1 (constructor only)",
        value_of(slot(c, 1))?,
        leaf(2),
    )?;
    expect(
        "C slot 2 (after the creation)",
        value_of(slot(c, 2))?,
        leaf(9),
    )?;
    // D: created by CREATE inside a call.
    expect(
        "D slot 0 (constructor 1, then 5)",
        value_of(slot(d, 0))?,
        leaf(5),
    )?;
    expect(
        "D slot 1 (stored then cleared, absent before: no op)",
        value_of(slot(d, 1))?,
        None,
    )?;
    // Account leaves carry the deployed runtime code.
    let runtime_hash = keccak256(RUNTIME);
    for (who, code_hash) in [
        (c, runtime_hash),
        (d, runtime_hash),
        (f, keccak256(FACTORY_RUNTIME)),
    ] {
        let account = bundle
            .state
            .get(&who)
            .and_then(|a| a.info.clone())
            .ok_or(format!("{who}: no account"))?;
        if account.code_hash != code_hash {
            return Err(format!("{who}: code hash"));
        }
        expect(
            &format!("{who} account leaf"),
            value_of(gov5_account_key(&who.into_array()))?,
            Some(Some(encode_gov5_account_value(
                account.nonce,
                &account.balance.to_be_bytes(),
                &code_hash.0,
            ))),
        )?;
    }

    // The block's operations, applied to the (empty) pre-block tree.
    let mut applied = QmdbLeafTree::new();
    applied
        .apply_sorted_ops(operations.clone())
        .map_err(|e| format!("apply: {e:?}"))?;
    for (key, value) in [
        (slot(c, 0), 7),
        (slot(c, 1), 2),
        (slot(c, 2), 9),
        (slot(d, 0), 5),
    ] {
        if applied.get(&key) != Some(word(value).as_slice()) {
            return Err(format!("tree value of {key:?}"));
        }
    }
    if applied.get(&slot(d, 1)).is_some() {
        return Err("tree holds D slot 1".into());
    }

    // A fresh rebuild from the executed post-state alone (every account
    // the block left alive and every non-zero slot), not from the operation
    // derivation, must give the same root.
    let mut fresh = Vec::new();
    for (address, account) in &run.bundle.state {
        let Some(info) = &account.info else { continue };
        let address = address.into_array();
        fresh.push(QmdbOperation {
            key: gov5_account_key(&address),
            value: Some(encode_gov5_account_value(
                info.nonce,
                &info.balance.to_be_bytes(),
                &info.code_hash.0,
            )),
        });
        for (key, value) in &account.storage {
            if !value.present_value.is_zero() {
                fresh.push(QmdbOperation {
                    key: gov5_storage_key(&address, &key.to_be_bytes()),
                    value: Some(value.present_value.to_be_bytes::<32>().to_vec()),
                });
            }
        }
    }
    let mut rebuilt = QmdbLeafTree::new();
    rebuilt
        .apply_sorted_ops(fresh)
        .map_err(|e| format!("rebuild: {e:?}"))?;
    if applied.root() != rebuilt.root() {
        return Err("root differs from a fresh rebuild of the post-state".into());
    }
    Ok(())
}

#[test]
fn constructor_stored_slots_are_in_the_qmdb_write_set() {
    let run = execute();
    check(&run, &run.bundle).unwrap();
}

/// Mutation evidence: the bug gov5 found (a created account's slots compared
/// against a value read after its constructor ran, instead of the 0 they
/// had before the block) drops the constructor-only slot, and [`check`]
/// catches it.
///
/// The literal mutation "take the original from the pre-block state reader"
/// is a no-op here: before the block a created account has no storage, so
/// the reader returns 0, the value the bundle already holds. The mutation
/// that reproduces the drop takes the original from the state after the
/// creation (the constructor's writes: slot 0 = 1, slot 1 = 2).
#[test]
fn constructor_slots_with_a_post_constructor_original_fail_the_check() {
    let run = execute();
    let mut mutated = run.bundle.clone();
    for who in [run.c, run.d] {
        let account = mutated.state.get_mut(&who).expect("created");
        assert!(
            account.original_info.is_none(),
            "{who} created in the block"
        );
        for (key, constructor) in [(0u64, 1u64), (1, 2)] {
            if let Some(slot) = account.storage.get_mut(&U256::from(key)) {
                slot.previous_or_original_value = U256::from(constructor);
            }
        }
    }
    let error = check(&run, &mutated).expect_err("the mutation must fail the check");
    assert!(error.starts_with("C slot 1"), "{error}");

    // The literal pre-block-reader mutation changes nothing.
    let mut literal = run.bundle.clone();
    for who in [run.c, run.d] {
        for slot in literal.state.get_mut(&who).unwrap().storage.values_mut() {
            slot.previous_or_original_value = U256::ZERO;
        }
    }
    assert_eq!(literal, run.bundle);
}
