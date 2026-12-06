//! Profile 1 (AM2): the leader's builder packs up to `hotstuff.maxBlockBytes`
//! with the header it will be sealed with. The consensus layer seals a built
//! block with the QC in its extra data (up to 4,096 bytes), after the build;
//! the builder reserves the largest Profile-1 header, so the sealed block
//! passes the follower's `block_size` id and the import's cap.
//!
//! Real: `native_payload::default_n42_payload` over `N42EvmConfig` and a reth
//! `Pool`; `n42_consensus::profile1_block_wire_length`, the gov5 wire measure
//! of the deferred check's `block_size` and of import's cap.
//! Simulated: the provider (reth `MockEthProvider`), the pool's validator,
//! skip-state-root, and the seal (the built header with a 4,096-byte extra).
//! This file installs a process-wide Profile-1 configuration with a small
//! `maxBlockBytes`, so it is its own test binary.

use alloy_consensus::{Header, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::PayloadAttributes;
use n42_chainspec::profile1::{N42Profile, Profile1Config, profile1_chain_spec};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::native_payload::{default_n42_payload, profile1_max_header_rlp_length};
use n42_node::native_pool::N42PooledTransaction;
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_basic_payload_builder::{BuildArguments, PayloadConfig};
use reth_chainspec::ChainSpec;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::Transaction;
use reth_primitives_traits::{SealedHeader, SignedTransaction};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction as _, TransactionOrigin,
    TransactionPool, TransactionPoolExt, blobstore::InMemoryBlobStore,
    noop::MockTransactionValidator,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const GAS_LIMIT: u64 = 480_000_000;
const RECIPIENT: Address = Address::repeat_byte(0x77);
/// `hotstuff.maxBlockBytes` of this test: room for about 130 transfers
/// beside the reserved header.
const MAX_BLOCK_BYTES: u64 = 20_000;
const SENDERS: u16 = 300;

type TestPool = Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
>;

fn key(seed: u16) -> (Keypair, Address) {
    let secret = keccak256([b"p1-block-size-".as_slice(), &seed.to_be_bytes()].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    coinbase: Address,
}

fn chain() -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    for seed in 0..SENDERS {
        genesis["alloc"][key(seed).1.to_string()] =
            serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    let coinbase = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    Chain {
        spec: Arc::new(spec),
        config,
        coinbase,
    }
}

fn transfer(spec: &ChainSpec, seed: u16) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(1),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_built_to_the_cap_passes_block_size_with_a_4096_byte_extra() {
    let chain = chain();
    let mut config = chain.config.clone();
    config.max_block_bytes = MAX_BLOCK_BYTES;
    n42_chainspec::profile1::install_n42_profile(Some(N42Profile::Profile1)).expect("profile");
    assert!(n42_chainspec::profile1::install_profile1_config(config));
    let limit = MAX_BLOCK_BYTES as usize;

    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in &chain.spec.genesis.alloc {
        let mut extended = ExtendedAccount::new(account.nonce.unwrap_or_default(), account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        provider.add_account(*who, extended);
    }
    let parent = SealedHeader::new(
        chain.spec.genesis_header().clone(),
        chain.spec.genesis_hash(),
    );
    provider.add_block(
        parent.hash(),
        Block {
            header: parent.header().clone(),
            body: Default::default(),
        },
    );

    let pool: TestPool = Pool::new(
        MockTransactionValidator::<N42PooledTransaction>::default(),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig::default().with_disabled_protocol_base_fee(),
    );
    let mut info = pool.block_info();
    info.block_gas_limit = GAS_LIMIT;
    pool.set_block_info(info);
    let txs: Vec<_> = (0..SENDERS)
        .map(|seed| transfer(&chain.spec, seed))
        .collect();
    for tx in &txs {
        let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
        pool.add_transaction(
            TransactionOrigin::Local,
            N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
        )
        .await
        .expect("pooled");
    }

    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| {
        n42_consensus::Gov5Reward {
            address,
            amount: chain.config.dev_block_reward,
        }
    });
    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei");
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: chain.coinbase,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: Some(withdrawals.clone()),
        ..Default::default()
    };
    let args = BuildArguments::new(
        Default::default(),
        Default::default(),
        None,
        PayloadConfig::new(Arc::new(parent.clone()), attributes, Default::default()),
        Default::default(),
        None,
    );
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    let payload = default_n42_payload(
        evm_config,
        provider.clone(),
        pool.clone(),
        EthereumBuilderConfig::new()
            .with_gas_limit(GAS_LIMIT)
            .with_skip_state_root(true),
        args,
        |attributes| Box::new(pool.best_transactions_with_attributes(attributes)),
        &Default::default(),
    )
    .expect("the build")
    .into_payload()
    .expect("a payload");
    let block = payload.block();
    let raw: Vec<Bytes> = block
        .body()
        .transactions
        .iter()
        .map(|tx| tx.encoded_2718().into())
        .collect();
    let included = raw.len();
    assert!(
        included > 0 && included < SENDERS as usize,
        "{included} of {SENDERS} transactions: the cap must bind"
    );

    // The seal: the built header with the largest extra data a Profile-1
    // header carries (the QC envelope at 4,096 bytes).
    // `N42H`, the view (8 bytes), the QC and the seal.
    let qc = vec![
        0xab;
        n42_chainspec::profile1::PROFILE1_MAX_EXTRA_LEN
            - 4
            - 8
            - n42_chainspec::profile1::PROFILE1_SEAL_LEN
    ];
    assert_eq!(
        n42_chainspec::profile1::PROFILE1_MAX_EXTRA_LEN,
        n42_consensus::MAX_GOV5_HEADER_EXTRA_BYTES
    );
    let sealed: Header = Header {
        extra_data: n42_chainspec::profile1::profile1_extra(1, &qc),
        ..block.header().clone()
    };
    assert_eq!(
        sealed.extra_data.len(),
        n42_consensus::MAX_GOV5_HEADER_EXTRA_BYTES
    );
    let native = n42_chainspec::profile1::Profile1Header {
        header: sealed.clone(),
        mobile_registry_root: B256::ZERO,
    };
    let length = n42_consensus::profile1_block_wire_length(native.encode().len(), &raw, &rewards);
    let tx_length = raw.last().expect("a transaction").len() + 3;
    println!(
        "{included} transfers; sealed block {length} RLP bytes of {limit}; \
         largest Profile-1 header {}",
        profile1_max_header_rlp_length()
    );
    // Within the cap (block_size passes, as the import's cap does) ...
    assert!(length <= limit, "{length} > {limit}");
    // ... and at it: the reserve is the header's own width, not more than a
    // few transactions' worth.
    assert!(
        limit - length < 4 * tx_length,
        "{length} of {limit}: the builder left {} bytes",
        limit - length
    );
}
