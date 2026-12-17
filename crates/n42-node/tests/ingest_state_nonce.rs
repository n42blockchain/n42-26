//! Pool wedge fix (12-16, POOL-WEDGE-FIX-DESIGN-20261216.md): the trusted
//! ingest files every transaction against its sender's real state nonce.
//!
//! The wedge: with the old filing (`state_nonce = tx nonce`) a transaction
//! whose predecessor was refused at insert (pool full) went to pending with
//! a hole below it. No block ever touches that sender, so reth never
//! re-evaluates it; every build skips it as nonce-too-high, and pending
//! transactions are not lifetime-evicted. With the real nonce reth files it
//! as queued. Every test here runs with no block touching the sender.
//!
//! Simulated: a reth `Pool` (mock validator, not used by this path) with a
//! pending limit of 4, signed EIP-1559 transfers, state nonces given
//! directly or by a failing source.

use alloy_consensus::TxEip1559;
use alloy_primitives::{Address, Bytes, TxKind, U256, keccak256};
use n42_node::ingest::{DirectPoolIngest, PrevalidatedPool, StateNoncePool, StateNonces};
use n42_node::native_pool::N42PooledTransaction;
use n42_tx_types::N42TxEnvelope;
use reth_ethereum_primitives::Transaction;
use reth_primitives_traits::SignedTransaction;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction, SubPoolLimit, TransactionPool,
    blobstore::InMemoryBlobStore, noop::MockTransactionValidator,
};
use secp256k1::{Keypair, SecretKey};
use std::collections::HashMap;

type TestPool = Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
>;

fn key(seed: u8) -> (Keypair, Address) {
    let secret = keccak256([b"ingest-state-nonce-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

/// A transfer from `seed` at `nonce` paying `tip` (gwei).
fn tx(seed: u8, nonce: u64, tip: u128) -> N42PooledTransaction {
    let signed: N42TxEnvelope = sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: 1144,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 1_000_000_000_000,
            max_priority_fee_per_gas: tip * 1_000_000_000,
            to: TxKind::Call(Address::with_last_byte(7)),
            value: U256::from(1),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into();
    N42PooledTransaction::try_from_consensus(
        SignedTransaction::try_into_recovered(signed).expect("recover"),
    )
    .expect("pooled")
}

/// A pool whose pending sub-pool holds at most 4 transactions.
fn pool() -> TestPool {
    let limit = SubPoolLimit::new(4, usize::MAX);
    Pool::new(
        MockTransactionValidator::<N42PooledTransaction>::default(),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig {
            pending_limit: limit,
            basefee_limit: limit,
            ..PoolConfig::default().with_disabled_protocol_base_fee()
        },
    )
}

fn pending_of(pool: &TestPool, sender: Address) -> Vec<u64> {
    let mut nonces: Vec<u64> = pool
        .pending_transactions()
        .iter()
        .filter(|tx| tx.sender() == sender)
        .map(|tx| tx.nonce())
        .collect();
    nonces.sort_unstable();
    nonces
}

fn queued_of(pool: &TestPool, sender: Address) -> Vec<u64> {
    let mut nonces: Vec<u64> = pool
        .queued_transactions()
        .iter()
        .filter(|tx| tx.sender() == sender)
        .map(|tx| tx.nonce())
        .collect();
    nonces.sort_unstable();
    nonces
}

const A: u8 = 1;
const B: u8 = 2;

/// Pending is full of B (tip 5); A's nonce 0 (tip 1) is refused at insert;
/// A's nonces 1..=3 (tip 50) follow. Returns the pool.
fn fill_and_gap(real_nonce: bool) -> TestPool {
    let pool = pool();
    let (a, b) = (key(A).1, key(B).1);
    let state = HashMap::from([(a, 0u64), (b, 0u64)]);
    let results = pool.add_prevalidated_with_nonces((0..4).map(|n| tx(B, n, 5)).collect(), &state);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    let refused = pool.add_prevalidated_with_nonces(vec![tx(A, 0, 1)], &state);
    assert!(refused[0].is_err(), "A0 is the worst: refused at insert");
    for nonce in 1..=3 {
        // The old filing named each transaction's own nonce as the state
        // nonce; the fix names the sender's real one (0).
        let nonces = if real_nonce {
            state.clone()
        } else {
            HashMap::from([(a, nonce)])
        };
        let _ = pool.add_prevalidated_with_nonces(vec![tx(A, nonce, 50)], &nonces);
    }
    pool
}

/// Condition (1): the gapped successors go to queued at insert, with no
/// block touching the sender, and pending keeps the includable B run.
/// Negative control: the old filing puts them in pending above a hole.
#[test]
fn a_transaction_above_a_refused_nonce_is_queued_not_pending() {
    let (a, b) = (key(A).1, key(B).1);
    let fixed = fill_and_gap(true);
    assert!(pending_of(&fixed, a).is_empty(), "nothing of A is pending");
    assert_eq!(queued_of(&fixed, a), vec![1, 2, 3], "A1..A3 wait in queued");
    assert_eq!(
        pending_of(&fixed, b),
        vec![0, 1, 2, 3],
        "B stays includable"
    );

    let old = fill_and_gap(false);
    assert_eq!(
        pending_of(&old, a),
        vec![1, 2, 3],
        "negative control: the old filing wedges A1..A3 in pending above the hole"
    );

    // The missing nonce, resent, is accepted and promotes the run.
    let state = HashMap::from([(a, 0u64)]);
    let results = fixed.add_prevalidated_with_nonces(vec![tx(A, 0, 60)], &state);
    assert!(results[0].is_ok(), "{results:?}");
    // A0 promotes the run; the pending limit (4) then trims the pool, and
    // reth trims a sender from the top, so what stays pending is a
    // contiguous run from A0, never a hole.
    let pending = pending_of(&fixed, a);
    assert!(
        pending.first() == Some(&0) && pending.windows(2).all(|w| w[1] == w[0] + 1),
        "A's pending run starts at A0 without a hole: {pending:?}"
    );
    assert!(
        pending.len() >= 2,
        "the resend promoted queued A1: {pending:?}"
    );
}

/// Reth's discard of a pooled transaction removes its descendants with it
/// (`TxPool::discard_worst` → `remove_descendants`): no gapped successor
/// stays behind in pending.
#[test]
fn a_discard_takes_the_senders_higher_nonces_with_it() {
    let pool = pool();
    let (a, b) = (key(A).1, key(B).1);
    let state = HashMap::from([(a, 0u64), (b, 0u64)]);
    let results = pool.add_prevalidated_with_nonces((0..4).map(|n| tx(A, n, 1)).collect(), &state);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    // B at a higher tip pushes A's worst out.
    let _ = pool.add_prevalidated_with_nonces(vec![tx(B, 0, 50)], &state);
    let left = pending_of(&pool, a);
    assert!(
        left.windows(2).all(|w| w[1] == w[0] + 1) && left.first().is_none_or(|n| *n == 0),
        "A's pending run has no hole: {left:?}"
    );
    assert!(queued_of(&pool, a).is_empty());
}

/// Condition (2): Profile 1 executes with depth 1, so the latest state can
/// trail a committed block. A transaction whose predecessor is still in
/// the pool (the block that includes it is committed, not yet executed:
/// the state nonce still names the predecessor) is filed pending,
/// contiguous with the pool's copy; not refused, not queued.
#[test]
fn a_successor_of_a_pooled_transaction_is_pending_while_state_trails() {
    let pool = pool();
    let a = key(A).1;
    let state = HashMap::from([(a, 0u64)]);
    assert!(pool.add_prevalidated_with_nonces(vec![tx(A, 0, 5)], &state)[0].is_ok());
    let results = pool.add_prevalidated_with_nonces(vec![tx(A, 1, 5)], &state);
    assert!(results[0].is_ok(), "{results:?}");
    assert_eq!(pending_of(&pool, a), vec![0, 1]);
    assert!(queued_of(&pool, a).is_empty());
    // A nonce below the state nonce is refused, never inserted.
    let later = HashMap::from([(a, 2u64)]);
    let results = pool.add_prevalidated_with_nonces(vec![tx(A, 1, 9)], &later);
    assert!(results[0].is_err(), "{results:?}");
}

/// A failing nonce source refuses the whole batch: nothing is filed
/// against a guessed nonce.
#[test]
fn an_unreadable_state_refuses_the_batch() {
    struct Failing;
    impl StateNonces for Failing {
        fn state_nonces(&self, _: &[Address]) -> Result<HashMap<Address, u64>, String> {
            Err("provider down".into())
        }
    }
    let inner = pool();
    let ingest = StateNoncePool::new(inner.clone(), Failing);
    let batch = vec![tx(A, 0, 5), tx(B, 0, 5)];
    let results = ingest.add_prevalidated(batch);
    assert!(results.iter().all(Result::is_err), "{results:?}");
    assert_eq!(inner.pool_size().total, 0, "nothing filed");
}
