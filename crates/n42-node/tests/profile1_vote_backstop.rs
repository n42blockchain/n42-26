//! Profile 1 (devlog-227): the Round-1 vote backstop on the five block
//! shapes the deferred includability check accepts but execution refuses
//! (devlog-226 / branch test/includability-soundness).
//!
//! Under the final includability rule (devlog-228) the real
//! `DeferredChecker::check` now refuses each shape with a named check id,
//! and the stock import (`BasicBlockExecutor` over `N42EvmConfig`) fails, so
//! the node never reports `BlockImportedWithParent`. The block is fed to a
//! Profile-1 consensus engine that runs the check
//! (`set_round1_check_required(true)`): its proposal, the check's verdict
//! (`BlockRefused`), and no import. No Round-1 vote is cast. A control block
//! (Checked and imported) does get the vote on the same path.
//!
//! The backstop itself (a block the check passes but whose import fails
//! gets no vote) is kept at engine level in
//! `backstop_checked_but_not_imported_gets_no_vote`: `BlockChecked`
//! without `BlockImportedWithParent`.
//!
//! The proposals commit to their real transaction and rewards roots, so
//! the binding stage passes and the per-transaction stages decide.
//!
//! Real: `DeferredChecker` with the header and parent-result registries it
//! reads, `N42EvmConfig` / `BasicBlockExecutor`, `ConsensusEngine` with
//! H2-v4 signing and Profile-1 vote rules. Simulated: the provider (reth
//! `MockEthProvider` holding the genesis alloc), skip-state-root, the
//! orchestrator (its `deferred_check` -> `BlockChecked` and
//! `new_payload` Valid -> `BlockImportedWithParent` mapping is applied by
//! hand here; it is tested in n42-consensus-service).

use alloy_consensus::{BlockBody, EMPTY_ROOT_HASH, Header, TxEip1559, TxEip7702};
use alloy_eips::eip2718::Encodable2718;
use alloy_eips::eip7702::{Authorization, SignedAuthorization};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::ExecutionData;
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{
    PROFILE1_REQUESTS_HASH, Profile1Config, Profile1Header, profile1_chain_spec,
};
use n42_consensus::{
    ConsensusEngine, ConsensusEvent, EngineOutput, ExecutedFields, LeaderSchedule, ValidatorSet,
    VoteRules,
};
use n42_consensus_service::deferred_check::{CheckId, DeferredCheck};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::el::DeferredChecker;
use n42_primitives::{
    BlsSecretKey, ConsensusMessage, QuorumCertificate,
    consensus::{H2V4ChainIdentity, Proposal},
};
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope, Receipt};
use reth_chainspec::{ChainSpec, EthChainSpec};
use reth_ethereum_primitives::Transaction;
use reth_evm::execute::{BasicBlockExecutor, BlockExecutionOutput, Executor};
use reth_primitives_traits::{
    RecoveredBlock, SealedHeader, SignedTransaction, crypto::secp256k1::sign_message,
};
use reth_provider::{
    StateProviderFactory as _,
    test_utils::{ExtendedAccount, MockEthProvider},
};
use reth_testing_utils::generators::sign_tx_with_key_pair;
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

const GAS_LIMIT: u64 = 480_000_000;
const BASE_FEE: u64 = 875_000_000;
const FEE_CAP: u128 = 2_000_000_000;
const ETH: u64 = 1_000_000_000_000_000_000;
/// An existing account every spender pays.
const RECIPIENT: Address = Address::repeat_byte(0x77);
/// A contract whose code is `PUSH1 0 PUSH1 0 REVERT`.
const REVERTER: Address = Address::repeat_byte(0x66);

/// Funded at genesis.
const PAYER: u8 = 1;
const SPONSOR: u8 = 2;
const AUTHORITY: u8 = 3;
/// Funded and already delegated (EIP-7702) to `REVERTER` at genesis.
const DELEGATED: u8 = 4;
/// Not in the genesis alloc.
const FRESH: u8 = 10;
const FRESH_2: u8 = 11;
/// Funded at genesis: the type-4 payer of case A.
const T4_PAYER: u8 = 6;
/// In the genesis alloc with 1 wei: the payee of case A.
const PAYEE: u8 = 5;

fn key(seed: u8) -> (Keypair, Address, B256) {
    let secret = keccak256([b"p1-incl-sound-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address, secret)
}

fn addr(seed: u8) -> Address {
    key(seed).1
}

fn delegation(to: Address) -> Bytes {
    [&[0xef, 0x01, 0x00][..], to.as_slice()].concat().into()
}

#[derive(Clone, Debug, Default)]
struct Acct {
    nonce: u64,
    balance: U256,
    code: Option<Bytes>,
    storage: BTreeMap<B256, U256>,
}

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    coinbase: Address,
    genesis_header: Profile1Header,
}

fn chain() -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    for seed in [PAYER, SPONSOR, AUTHORITY] {
        genesis["alloc"][addr(seed).to_string()] =
            serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    genesis["alloc"][addr(DELEGATED).to_string()] = serde_json::json!({
        "balance": "0x56bc75e2d63100000",
        "code": delegation(REVERTER).to_string(),
    });
    genesis["alloc"][RECIPIENT.to_string()] = serde_json::json!({ "balance": "0x1" });
    genesis["alloc"][addr(T4_PAYER).to_string()] =
        serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    genesis["alloc"][addr(PAYEE).to_string()] = serde_json::json!({ "balance": "0x1" });
    genesis["alloc"][REVERTER.to_string()] =
        serde_json::json!({ "balance": "0x0", "code": "0x60006000fd" });
    let coinbase = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let (spec, config, genesis_header) =
        profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    assert_eq!(spec.genesis.gas_limit, GAS_LIMIT);
    Chain {
        spec: Arc::new(spec),
        config,
        coinbase,
        genesis_header,
    }
}

fn genesis_model(spec: &ChainSpec) -> BTreeMap<Address, Acct> {
    spec.genesis
        .alloc
        .iter()
        .map(|(who, account)| {
            (
                *who,
                Acct {
                    nonce: account.nonce.unwrap_or_default(),
                    balance: account.balance,
                    code: account.code.clone(),
                    storage: account
                        .storage
                        .iter()
                        .flatten()
                        .map(|(slot, value)| (*slot, U256::from_be_bytes(value.0)))
                        .collect(),
                },
            )
        })
        .collect()
}

fn provider(
    chain: &Chain,
    model: &BTreeMap<Address, Acct>,
    head: &SealedHeader<Header>,
) -> MockEthProvider<N42Primitives> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in model {
        let mut extended = ExtendedAccount::new(account.nonce, account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        provider.add_account(*who, extended.extend_storage(account.storage.clone()));
    }
    provider.add_block(
        head.hash(),
        Block {
            header: head.header().clone(),
            body: Default::default(),
        },
    );
    provider
}

fn cache_db(model: &BTreeMap<Address, Acct>) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in model {
        let mut info = AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            ..Default::default()
        };
        if let Some(code) = &account.code {
            info.code_hash = keccak256(code);
            info.code = Some(Bytecode::new_raw(code.clone()));
        }
        db.insert_account_info(who, info);
        for (slot, value) in &account.storage {
            db.insert_account_storage(who, &U256::from_be_bytes(slot.0), value);
        }
    }
    db
}

fn send(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    to: Address,
    value: U256,
    gas: u64,
    tip: u128,
) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: tip,
            to: TxKind::Call(to),
            value,
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

fn authorize(spec: &ChainSpec, seed: u8, delegate: Address, nonce: u64) -> SignedAuthorization {
    let auth = Authorization {
        chain_id: U256::from(spec.chain.id()),
        address: delegate,
        nonce,
    };
    let signature = sign_message(key(seed).2, auth.signature_hash()).expect("sign");
    auth.into_signed(signature)
}

/// `SPONSOR`'s type-4 transaction (nonce 0) carrying `auths`, a zero-value
/// call to `RECIPIENT`.
fn set_code(spec: &ChainSpec, auths: Vec<SignedAuthorization>) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(SPONSOR).0,
        Transaction::Eip7702(TxEip7702 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: 500_000,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: 1_000_000_000,
            to: RECIPIENT,
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: auths,
            input: Bytes::new(),
        }),
    )
    .into()
}

/// The rewards this chain pays at every block (A8): `devBlockReward` to
/// the coinbase and to the faucet.
fn rewards(chain: &Chain) -> Vec<alloy_eips::eip4895::Withdrawal> {
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| {
        n42_consensus::Gov5Reward {
            address,
            amount: chain.config.dev_block_reward,
        }
    });
    n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei")
}

/// Block 1 on genesis carrying `txs`, for the stock import.
fn hand_block(chain: &Chain, txs: Vec<N42TxEnvelope>) -> RecoveredBlock<Block> {
    let senders = txs
        .iter()
        .map(|tx| tx.try_recover().expect("sender"))
        .collect();
    let header = Header {
        number: 1,
        timestamp: chain.spec.genesis.timestamp + 1,
        parent_hash: chain.spec.genesis_hash(),
        beneficiary: chain.coinbase,
        gas_limit: GAS_LIMIT,
        base_fee_per_gas: Some(BASE_FEE),
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals_root: Some(EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(1),
        ..Default::default()
    };
    RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: txs,
                ommers: vec![],
                withdrawals: Some(rewards(chain).into()),
            },
        },
        senders,
    )
}

/// The proposal of genesis's child carrying `txs`, its header admitted as
/// the follower's proposal path does. The header commits to the
/// transactions and to this chain's rewards (the binding stage passes);
/// `salt` makes each proposal distinct. The payload is built as the network
/// layer builds it (`ExecutionData::from_block_unchecked`).
fn proposal(chain: &Chain, txs: &[N42TxEnvelope], salt: u64) -> ExecutionData {
    let genesis_hash = chain.genesis_header.hash();
    let fields = ExecutedFields::carried_by(&chain.genesis_header.header);
    let timestamp = chain.spec.genesis.timestamp + 1 + salt;
    let raw: Vec<Bytes> = txs.iter().map(|tx| tx.encoded_2718().into()).collect();
    let transactions_root =
        alloy_consensus::proofs::ordered_trie_root_with_encoder(&raw, |tx, buf| {
            buf.extend_from_slice(tx)
        });
    let withdrawals = rewards(chain);
    let withdrawals_root = n42_consensus::gov5_native_rewards_root(
        &n42_consensus::gov5_withdrawals_to_rewards(&withdrawals),
    );
    let header = Profile1Header {
        header: Header {
            parent_hash: genesis_hash,
            beneficiary: chain.coinbase,
            transactions_root,
            withdrawals_root: Some(withdrawals_root),
            state_root: fields.state_root,
            receipts_root: fields.receipts_root,
            logs_bloom: fields.logs_bloom,
            gas_used: fields.gas_used,
            requests_hash: Some(fields.requests_hash),
            number: 1,
            gas_limit: GAS_LIMIT,
            timestamp,
            base_fee_per_gas: Some(BASE_FEE),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: Some(1),
            ommers_hash: B256::ZERO,
            extra_data: n42_chainspec::profile1::profile1_extra(1, &[]),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    };
    let hash = n42_consensus::remember_gov5_native_header(&header.encode());
    let block = alloy_consensus::Block::<N42TxEnvelope> {
        header: header.header,
        body: alloy_consensus::BlockBody {
            transactions: txs.to_vec(),
            ommers: Vec::new(),
            withdrawals: Some(withdrawals.into()),
        },
    };
    ExecutionData::from_block_unchecked(hash, &block)
}

/// The follower's pre-vote verdict on genesis's child carrying `txs`.
fn verdict(chain: &Chain, txs: &[N42TxEnvelope], salt: u64) -> DeferredCheck {
    let model = genesis_model(&chain.spec);
    n42_consensus::remember_gov5_native_header(&chain.genesis_header.encode());
    let _ = n42_consensus::remember_executed_fields(
        chain.genesis_header.hash(),
        ExecutedFields::carried_by(&chain.genesis_header.header),
    );
    let genesis = SealedHeader::new(
        chain.spec.genesis_header().clone(),
        chain.spec.genesis_hash(),
    );
    let state = provider(chain, &model, &genesis);
    let checker = DeferredChecker::new(chain.spec.clone(), move |hash| {
        state.state_by_block_hash(hash).ok()
    });
    checker.check(&proposal(chain, txs, salt))
}

/// The stock import of block 1 carrying `txs` (fast transfers on or off).
fn import(
    chain: &Chain,
    txs: &[N42TxEnvelope],
    fast: bool,
) -> Result<BlockExecutionOutput<Receipt>, String> {
    let model = genesis_model(&chain.spec);
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(fast),
    );
    BasicBlockExecutor::new(evm_config, cache_db(&model))
        .execute(&hand_block(chain, txs.to_vec()))
        .map_err(|error| error.to_string())
}

fn statuses(output: &BlockExecutionOutput<Receipt>) -> Vec<(bool, u64)> {
    let mut last = 0;
    output
        .result
        .receipts
        .iter()
        .map(|r| {
            let used = r.cumulative_gas_used - last;
            last = r.cumulative_gas_used;
            (r.success, used)
        })
        .collect()
}

fn report(
    case: &str,
    check: &DeferredCheck,
    import: &Result<BlockExecutionOutput<Receipt>, String>,
) {
    match import {
        Ok(output) => println!(
            "[{case}] check: {check:?}; import: OK, receipts (success, gas) {:?}",
            statuses(output)
        ),
        Err(error) => println!("[{case}] check: {check:?}; import: BlockExecutionError: {error}"),
    }
}

/// A type-4 transaction from `seed`.
#[allow(clippy::too_many_arguments)]
fn type4(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    to: Address,
    value: U256,
    gas: u64,
    tip: u128,
    auths: Vec<SignedAuthorization>,
) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip7702(TxEip7702 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: tip,
            to,
            value,
            access_list: Default::default(),
            authorization_list: auths,
            input: Bytes::new(),
        }),
    )
    .into()
}

/// A zero-value call from `seed` with `len` non-zero calldata bytes.
fn calldata_tx(spec: &ChainSpec, seed: u8, len: usize, gas: u64, tip: u128) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: tip,
            to: TxKind::Call(RECIPIENT),
            value: U256::ZERO,
            access_list: Default::default(),
            input: vec![0xff; len].into(),
        }),
    )
    .into()
}

/// The check's intrinsic gas of a type-4 value transfer to an existing
/// account with one authorization under Amsterdam (EIP-2780 base 12,000 +
/// cold account 3,000 + value 6,000 + per-authorization 7,816).
const TYPE4_CHECK_INTRINSIC: u64 = 12_000 + 3_000 + 6_000 + 7_816;

/// Non-zero calldata bytes of case B1, and the check's intrinsic gas of
/// that call (EIP-2780 base 12,000 + cold account 3,000 + 16 per byte).
const B1_LEN: usize = 10_000;
const B1_CHECK_INTRINSIC: u64 = 12_000 + 3_000 + 16 * B1_LEN as u64;
/// Case B2: a floor above 2^24 (the EIP-7825 / EIP-8037 execution cap).
const B2_LEN: usize = 450_000;
const B2_GAS: u64 = 40_000_000;

/// The verdict and the hash of genesis's child carrying `txs`.
fn checked_block(chain: &Chain, txs: &[N42TxEnvelope], salt: u64) -> (DeferredCheck, B256) {
    let check = verdict(chain, txs, salt);
    // `proposal` is deterministic: the same salt names the same header.
    let hash = proposal(chain, txs, salt).payload.block_hash();
    (check, hash)
}

/// A Profile-1 engine for a non-leader of 4 validators, running the
/// deferred check, and the current view's leader's proposal of `block`.
fn engine_with_proposal(
    chain: &Chain,
    block: B256,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let sks: Vec<_> = (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0xb0 + i; 32]).expect("key"))
        .collect();
    let infos: Vec<_> = sks
        .iter()
        .enumerate()
        .map(|(i, sk)| n42_chainspec::ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let set = ValidatorSet::new(&infos, 1);
    let probe = {
        let (tx, _rx) = mpsc::channel(16);
        let mut engine = ConsensusEngine::new(0, sks[0].clone(), set.clone(), 24_000, 96_000, tx);
        engine.set_leader_schedule(LeaderSchedule {
            tenure: 1,
            rotate_on_timeout_from: Some(0),
        });
        engine.current_leader_index()
    };
    let me = (probe + 1) % 4;
    let (tx, rx) = mpsc::channel(4096);
    let mut engine = ConsensusEngine::new(me, sks[me as usize].clone(), set, 24_000, 96_000, tx);
    engine.enable_h2_v4_signing(H2V4ChainIdentity {
        chain_id: chain.spec.chain().id(),
        genesis_hash: chain.spec.genesis_hash(),
    });
    engine.set_vote_rules(VoteRules::PROFILE1);
    engine.set_leader_schedule(LeaderSchedule {
        tenure: 1,
        rotate_on_timeout_from: Some(0),
    });
    engine.set_round1_check_required(true);
    let view = engine.current_view();
    let leader = engine.current_leader_index();
    assert_ne!(leader, me);
    let profile = engine.signing_profile();
    let proposal = Proposal {
        view,
        block_hash: block,
        justify_qc: QuorumCertificate::genesis(),
        proposer: leader,
        signature: profile.sign(
            &sks[leader as usize],
            &profile.proposal_message(view, block, &None),
        ),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    };
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )))
        .expect("the proposal is accepted");
    (engine, rx)
}

fn round1_votes(rx: &mut mpsc::Receiver<EngineOutput>) -> usize {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|output| {
            matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                    | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(_))
            )
        })
        .count()
}

/// What the orchestrator gives the engine for this block: the check's
/// verdict, then `BlockImportedWithParent` only when the import is Valid.
/// Returns the Round-1 votes cast.
fn engine_votes(
    chain: &Chain,
    block: B256,
    check: &DeferredCheck,
    import: &Result<BlockExecutionOutput<Receipt>, String>,
) -> usize {
    let (mut engine, mut rx) = engine_with_proposal(chain, block);
    let parent = chain.spec.genesis_hash();
    match check {
        DeferredCheck::Checked => engine
            .process_event(ConsensusEvent::BlockChecked {
                block_hash: block,
                parent_hash: parent,
            })
            .expect("checked"),
        DeferredCheck::Refused(_) => engine
            .process_event(ConsensusEvent::BlockRefused(block))
            .expect("refused"),
        DeferredCheck::Retry(_) | DeferredCheck::Unsupported => {}
    }
    if import.is_ok() {
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: parent,
            })
            .expect("imported");
    }
    round1_votes(&mut rx)
}

/// One unsound shape: the final rule refuses it with `id`, the import
/// fails, and no Round-1 vote is cast.
fn assert_no_vote(chain: &Chain, name: &str, txs: &[N42TxEnvelope], salt: u64, id: CheckId) {
    let (check, block) = checked_block(chain, txs, salt);
    let result = import(chain, txs, false);
    report(name, &check, &result);
    assert_eq!(check.check_id(), Some(id), "{name}: {check:?}");
    assert!(result.is_err(), "{name}: the import refuses the block");
    assert_eq!(
        engine_votes(chain, block, &check, &result),
        0,
        "{name}: no Round-1 vote"
    );
}

/// The backstop (devlog-227), at engine level: a block whose check verdict
/// is Checked but whose import never reports Valid (no
/// `BlockImportedWithParent`) gets no Round-1 vote; once the import is
/// reported, it does.
#[test]
fn backstop_checked_but_not_imported_gets_no_vote() {
    let chain = chain();
    let block = B256::repeat_byte(0x42);
    let parent = chain.spec.genesis_hash();
    let (mut engine, mut rx) = engine_with_proposal(&chain, block);
    engine
        .process_event(ConsensusEvent::BlockChecked {
            block_hash: block,
            parent_hash: parent,
        })
        .expect("checked");
    assert_eq!(round1_votes(&mut rx), 0, "checked, not imported: no vote");
    engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block,
            parent_hash: parent,
        })
        .expect("imported");
    assert_eq!(round1_votes(&mut rx), 1, "checked and imported: the vote");
}

/// Control: a block the check passes and the import accepts gets the vote
/// on the same path (the harness can vote). Under the final rule a sender's
/// worst-case cost is bounded by its parent balance, so the control's
/// senders are funded at genesis (an in-block credit no longer counts).
#[test]
fn control_checked_and_imported_votes() {
    let chain = chain();
    let value = U256::from(ETH);
    let txs = vec![
        send(
            &chain.spec,
            PAYER,
            0,
            addr(FRESH),
            value,
            300_000,
            1_000_000_000,
        ),
        send(
            &chain.spec,
            SPONSOR,
            0,
            RECIPIENT,
            value / U256::from(2),
            21_000,
            1_000_000_000,
        ),
    ];
    let (check, block) = checked_block(&chain, &txs, 202);
    let result = import(&chain, &txs, false);
    report("control", &check, &result);
    assert_eq!(check, DeferredCheck::Checked);
    assert!(result.is_ok());
    assert_eq!(engine_votes(&chain, block, &check, &result), 1);
}

/// 1a: a 1 ETH credit to a fresh account at gasLimit 21,000. Under
/// EIP-8037 the new account's state gas runs the payer out of gas, the
/// value never arrives, and the fresh account's spend fails the block.
#[test]
fn shape_1a_credit_to_a_fresh_account_at_21000() {
    let chain = chain();
    let value = U256::from(ETH);
    let txs = vec![
        send(
            &chain.spec,
            PAYER,
            0,
            addr(FRESH),
            value,
            21_000,
            1_000_000_000,
        ),
        send(
            &chain.spec,
            FRESH,
            0,
            RECIPIENT,
            value / U256::from(2),
            21_000,
            1_000_000_000,
        ),
    ];
    assert_no_vote(&chain, "1a", &txs, 200, CheckId::Balance);
}

/// Type-4 payer halting on authorization gas: the payer's gasLimit covers
/// the check's intrinsic gas but not the authorization's runtime charges.
#[test]
fn shape_type4_payer_halts_on_authorization_gas() {
    let chain = chain();
    let value = U256::from(ETH);
    let payer = type4(
        &chain.spec,
        T4_PAYER,
        0,
        addr(PAYEE),
        value,
        TYPE4_CHECK_INTRINSIC,
        1_000_000_000,
        vec![authorize(&chain.spec, AUTHORITY, REVERTER, 0)],
    );
    let spend = send(
        &chain.spec,
        PAYEE,
        0,
        RECIPIENT,
        value / U256::from(2),
        21_000,
        1_000_000_000,
    );
    assert_no_vote(
        &chain,
        "type-4 payer",
        &[payer, spend],
        210,
        CheckId::Balance,
    );
}

/// Payee delegated in-block to reverting code: the payment reverts, the
/// payee's spend fails.
#[test]
fn shape_payee_delegated_in_block_to_reverting_code() {
    let chain = chain();
    let value = U256::from(ETH);
    let payee = addr(FRESH_2);
    let txs = vec![
        set_code(
            &chain.spec,
            vec![authorize(&chain.spec, FRESH_2, REVERTER, 0)],
        ),
        send(&chain.spec, PAYER, 0, payee, value, 100_000, 1_000_000_000),
        send(
            &chain.spec,
            FRESH_2,
            0,
            RECIPIENT,
            value / U256::from(2),
            21_000,
            1_000_000_000,
        ),
    ];
    assert_no_vote(
        &chain,
        "delegated payee",
        &txs,
        220,
        CheckId::AuthorityIsSender,
    );
}

/// 2a: an EIP-7702 authority that is also a sender; the authorization
/// bumps its nonce first, so its own transaction's nonce 0 fails.
#[test]
fn shape_2a_authority_that_is_also_a_sender() {
    let chain = chain();
    let txs = vec![
        set_code(
            &chain.spec,
            vec![authorize(&chain.spec, AUTHORITY, REVERTER, 0)],
        ),
        send(
            &chain.spec,
            AUTHORITY,
            0,
            RECIPIENT,
            U256::from(1),
            21_000,
            1_000_000_000,
        ),
    ];
    assert_no_vote(&chain, "2a", &txs, 230, CheckId::AuthorityIsSender);
}

/// Calldata floor: B1 (gasLimit at the check's intrinsic gas, below the
/// EIP-7623/7976 floor) and B2 (a floor above 2^24).
#[test]
fn shape_calldata_floor_b1_b2() {
    let chain = chain();
    let b1 = calldata_tx(
        &chain.spec,
        PAYER,
        B1_LEN,
        B1_CHECK_INTRINSIC,
        1_000_000_000,
    );
    assert_no_vote(&chain, "B1", &[b1], 240, CheckId::FloorGas);
    for (salt, gas, id) in [
        (241, B2_GAS, CheckId::ExecutionGasCap),
        (242, 1u64 << 24, CheckId::FloorGas),
    ] {
        let b2 = calldata_tx(&chain.spec, PAYER, B2_LEN, gas, 1_000_000_000);
        assert_no_vote(&chain, &format!("B2 gas {gas}"), &[b2], salt, id);
    }
}
