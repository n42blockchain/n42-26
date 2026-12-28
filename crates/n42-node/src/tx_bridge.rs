use crate::native_pool::N42PooledTransaction;
use crate::p1_admission::Profile1Refusal;
use alloy_consensus::transaction::TxHashRef as _;
use alloy_primitives::B256;
use n42_tx_types::N42TxEnvelope;
use reth_primitives_traits::SignedTransaction;
use reth_transaction_pool::{
    PoolTransaction, TransactionPool,
    error::{Eip7702PoolTransactionError, InvalidPoolTransactionError, PoolError, PoolErrorKind},
};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// A network transaction with its sender. A secp256k1 or 0x05 sender goes through
/// reth's shared cache when there is one (the same check as
/// `try_into_recovered`: the cache holds only senders recovered from the
/// transaction with that hash, and a failure is not cached).
fn recover_network_transaction(
    cache: Option<&reth_evm::SenderRecoveryCache>,
    tx: N42TxEnvelope,
) -> Option<reth_primitives_traits::Recovered<N42TxEnvelope>> {
    match (cache, &tx) {
        (Some(cache), N42TxEnvelope::Eth(_) | N42TxEnvelope::Falcon(_)) => cache
            .recover(&tx)
            .ok()
            .map(|sender| reth_primitives_traits::Recovered::new_unchecked(tx, sender)),
        _ => tx.try_into_recovered().ok(),
    }
}

/// Maximum number of recently-seen transaction hashes to track for dedup.
const RECENT_TX_CAPACITY: usize = 10_000;

/// At most one info line per this interval about network transactions the
/// pool refused for an EIP-7702 reason; the others are counted in the next.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Batched network transaction import payload sent from the orchestrator.
pub type TxImportBatch = Vec<Vec<u8>>;

/// The `reason` label of `n42_tx_import_refused_total` for a pool refusal of
/// a network transaction, or `None` when the pool already holds it (not a
/// refusal).
fn import_refusal_reason(error: &PoolError) -> Option<&'static str> {
    match &error.kind {
        PoolErrorKind::AlreadyImported => None,
        // A Profile-1 admission refusal (`crate::p1_admission`): dropped,
        // never relayed (a refused transaction raises no pending event) and
        // its peer not penalised.
        PoolErrorKind::InvalidTransaction(e) if Profile1Refusal::of(e).is_some() => {
            Profile1Refusal::of(e).map(Profile1Refusal::reason)
        }
        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(e)) => {
            Some(match e {
                Eip7702PoolTransactionError::InflightTxLimitReached => "eip7702_inflight_limit",
                Eip7702PoolTransactionError::OutOfOrderTxFromDelegated => "eip7702_gapped_nonce",
                Eip7702PoolTransactionError::AuthorityReserved => "eip7702_authority_reserved",
                _ => "eip7702_other",
            })
        }
        _ => Some("other"),
    }
}

/// FIFO set of recently imported network transaction hashes.
///
/// A hash can be taken out again ([`Self::unmark`]) when the pool refuses
/// the transaction. The removal is O(1): the queue entry stays behind and is
/// recognized as stale by its sequence number when it reaches the front, so
/// a later re-mark of the same hash is never dropped by the eviction of the
/// stale entry.
#[derive(Debug)]
struct RecentHashes {
    /// Insertion order: (hash, sequence number of that insertion).
    order: VecDeque<(B256, u64)>,
    /// Live hashes and the sequence number of their live queue entry.
    live: HashMap<B256, u64>,
    next_seq: u64,
    capacity: usize,
}

impl RecentHashes {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            order: VecDeque::with_capacity(capacity),
            live: HashMap::with_capacity(capacity),
            next_seq: 0,
            capacity,
        }
    }

    fn contains(&self, hash: &B256) -> bool {
        self.live.contains_key(hash)
    }

    fn mark(&mut self, hash: B256) {
        // A double insert would leave two live queue entries for one hash.
        if self.live.contains_key(&hash) {
            return;
        }
        if self.order.len() >= self.capacity
            && let Some((evicted, seq)) = self.order.pop_front()
            && self.live.get(&evicted) == Some(&seq)
        {
            self.live.remove(&evicted);
        }
        self.order.push_back((hash, self.next_seq));
        self.live.insert(hash, self.next_seq);
        self.next_seq += 1;
    }

    fn unmark(&mut self, hash: &B256) {
        self.live.remove(hash);
    }
}

/// Bridges the local transaction pool with the P2P network.
///
/// - **Outbound**: monitors the local pool for new transactions and sends them
///   to the orchestrator for broadcasting via GossipSub `/n42/mempool/1`.
/// - **Inbound**: receives transactions from the network and imports them into
///   the local pool as external transactions.
///
/// A FIFO dedup ring of imported hashes prevents echo broadcasting. A network
/// transaction is marked before its import and unmarked if the pool refuses
/// it, so the same transaction submitted locally later (e.g. a delegated
/// sender's second transaction, refused for the in-flight limit, resubmitted
/// after the first committed) is broadcast.
pub struct TxPoolBridge<Pool> {
    pool: Pool,
    import_rx: mpsc::Receiver<TxImportBatch>,
    broadcast_tx: mpsc::Sender<Vec<u8>>,
    recently_imported: RecentHashes,
    /// reth's shared secp256k1 sender cache: a sender recovered here is
    /// reused by the deferred proposal check and the engine's payload
    /// conversion of the block that carries the transaction.
    sender_cache: Option<reth_evm::SenderRecoveryCache>,
    /// When the last EIP-7702 refusal was logged at info, and how many were
    /// not logged since.
    last_refusal_log: Option<Instant>,
    unlogged_refusals: u64,
}

impl<Pool> TxPoolBridge<Pool>
where
    Pool: TransactionPool<Transaction = N42PooledTransaction> + Clone + 'static,
{
    pub fn new(
        pool: Pool,
        import_rx: mpsc::Receiver<TxImportBatch>,
        broadcast_tx: mpsc::Sender<Vec<u8>>,
    ) -> Self {
        Self {
            pool,
            import_rx,
            broadcast_tx,
            recently_imported: RecentHashes::with_capacity(RECENT_TX_CAPACITY),
            sender_cache: None,
            last_refusal_log: None,
            unlogged_refusals: 0,
        }
    }

    /// Recovers network transactions' senders through reth's shared cache.
    pub fn with_sender_recovery_cache(
        mut self,
        cache: Option<reth_evm::SenderRecoveryCache>,
    ) -> Self {
        self.sender_cache = cache;
        self
    }

    pub async fn run(mut self) {
        info!("TxPoolBridge started");
        let mut pending_listener = self.pool.pending_transactions_listener();

        loop {
            tokio::select! {
                tx_hash = pending_listener.recv() => {
                    match tx_hash {
                        Some(tx_hash) => self.handle_pending_transaction(tx_hash).await,
                        None => {
                            info!("pending transaction listener closed, shutting down TxPoolBridge");
                            break;
                        }
                    }
                }

                data = self.import_rx.recv() => {
                    match data {
                        Some(tx_batch) => self.handle_network_transactions(tx_batch).await,
                        None => {
                            info!("import channel closed, shutting down TxPoolBridge");
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Hands a newly pending pool transaction to the orchestrator for
    /// propagation, unless it came from the network.
    async fn handle_pending_transaction(&mut self, tx_hash: B256) {
        if self.is_recently_imported(&tx_hash) {
            return;
        }
        if let Some(pooled_tx) = self.pool.get(&tx_hash) {
            let tx: &N42TxEnvelope = pooled_tx.transaction.transaction();
            let encoded = alloy_rlp::encode(tx);
            debug!(%tx_hash, bytes = encoded.len(), "broadcasting local transaction");
            match self.broadcast_tx.try_send(encoded) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    tracing::warn!(%tx_hash, "broadcast channel closed, stopping propagation");
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(encoded)) => {
                    tracing::warn!(%tx_hash, "broadcast channel full, waiting to propagate");
                    if let Err(error) = self.broadcast_tx.send(encoded).await {
                        tracing::warn!(%tx_hash, error = %error, "broadcast propagation failed after backpressure wait");
                    }
                }
            }
        }
    }

    async fn handle_network_transactions(&mut self, tx_batch: TxImportBatch) {
        if tx_batch.is_empty() {
            return;
        }

        let mut pooled_txs = Vec::with_capacity(tx_batch.len());
        let mut tx_hashes = Vec::with_capacity(tx_batch.len());

        for tx_bytes in tx_batch {
            let tx: N42TxEnvelope = match alloy_rlp::Decodable::decode(&mut tx_bytes.as_slice()) {
                Ok(tx) => tx,
                Err(e) => {
                    warn!(error = %e, "failed to decode network transaction");
                    continue;
                }
            };

            let tx_hash = *tx.tx_hash();
            if self.pool.contains(&tx_hash) {
                continue;
            }

            let recovered = match recover_network_transaction(self.sender_cache.as_ref(), tx) {
                Some(r) => r,
                None => {
                    debug!(%tx_hash, "failed to recover sender from network transaction");
                    continue;
                }
            };

            let pooled = match N42PooledTransaction::try_from_consensus(recovered) {
                Ok(p) => p,
                Err(e) => {
                    debug!(%tx_hash, error = %e, "failed to convert network transaction for pool");
                    continue;
                }
            };

            // Marked before the import so its pending event is never taken
            // for a local transaction; unmarked below if the pool refuses it.
            self.mark_imported(tx_hash);
            tx_hashes.push(tx_hash);
            pooled_txs.push(pooled);
        }

        if pooled_txs.is_empty() {
            return;
        }

        let queued = tx_hashes.len();
        let results = self.pool.add_external_transactions(pooled_txs).await;
        let mut imported = 0usize;

        for (tx_hash, result) in tx_hashes.into_iter().zip(results) {
            match result {
                Ok(_) => imported += 1,
                Err(error) => self.on_import_refused(tx_hash, &error),
            }
        }

        debug!(
            imported,
            skipped = queued.saturating_sub(imported),
            "processed network transaction batch"
        );
    }

    /// A network transaction the pool did not take: unless the pool already
    /// holds it, forget its hash, so a later local submission of the same
    /// transaction is broadcast; count it, and log EIP-7702 refusals at info.
    fn on_import_refused(&mut self, tx_hash: B256, error: &PoolError) {
        let Some(reason) = import_refusal_reason(error) else {
            return;
        };
        self.recently_imported.unmark(&tx_hash);
        metrics::counter!("n42_tx_import_refused_total", "reason" => reason).increment(1);
        if !reason.starts_with("eip7702") {
            debug!(%tx_hash, error = %error, "failed to import network transaction");
            return;
        }
        let now = Instant::now();
        if self
            .last_refusal_log
            .is_some_and(|last| now.duration_since(last) < REFUSAL_LOG_INTERVAL)
        {
            self.unlogged_refusals += 1;
            debug!(%tx_hash, error = %error, reason, "pool refused a network transaction");
            return;
        }
        info!(
            %tx_hash,
            error = %error,
            reason,
            not_logged_since = self.unlogged_refusals,
            "pool refused a network transaction (EIP-7702 in-flight rule)"
        );
        self.last_refusal_log = Some(now);
        self.unlogged_refusals = 0;
    }

    fn is_recently_imported(&self, hash: &B256) -> bool {
        self.recently_imported.contains(hash)
    }

    fn mark_imported(&mut self, hash: B256) {
        self.recently_imported.mark(hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ingress files a gossiped secp256k1 sender in reth's shared cache
    /// (for the deferred check and the import), with the same outcome as
    /// `try_into_recovered`; a signature that does not recover is refused
    /// and not filed.
    #[test]
    fn network_transactions_file_their_senders() {
        use alloy_consensus::{TxEip1559, transaction::TxHashRef as _};
        use alloy_eips::eip2718::{Decodable2718 as _, Encodable2718 as _};
        use reth_ethereum_primitives::{Transaction, TransactionSigned};
        let key = secp256k1::Keypair::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes([0x11; 32]).unwrap(),
        );
        let signed: TransactionSigned = reth_testing_utils::generators::sign_tx_with_key_pair(
            key,
            Transaction::Eip1559(TxEip1559 {
                chain_id: 1144,
                gas_limit: 21_000,
                max_fee_per_gas: 2,
                ..Default::default()
            }),
        );
        let tx: N42TxEnvelope = signed.into();
        let cache = reth_evm::SenderRecoveryCache::new(16);
        let expected = tx.clone().try_into_recovered().expect("recovers");
        let recovered = recover_network_transaction(Some(&cache), tx.clone()).expect("recovers");
        assert_eq!(recovered.signer(), expected.signer());
        assert_eq!(cache.get(tx.tx_hash()), Some(expected.signer()));
        assert_eq!(
            recover_network_transaction(None, tx.clone())
                .expect("recovers")
                .signer(),
            expected.signer()
        );

        let mut raw = tx.encoded_2718();
        let len = raw.len();
        raw[len - 32..].fill(0xff);
        let bad = N42TxEnvelope::decode_2718_exact(&raw).expect("decodes");
        assert!(bad.clone().try_into_recovered().is_err());
        assert!(recover_network_transaction(Some(&cache), bad.clone()).is_none());
        assert_eq!(cache.get(bad.tx_hash()), None);
    }

    fn filler(i: usize) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        bytes[31] = 0x5a;
        B256::from(bytes)
    }

    fn assert_consistent(ring: &RecentHashes) {
        assert!(ring.order.len() <= ring.capacity);
        assert!(ring.live.len() <= ring.order.len());
        for (hash, seq) in &ring.live {
            assert!(
                ring.order.contains(&(*hash, *seq)),
                "every live hash has its queue entry"
            );
        }
    }

    #[test]
    fn test_mark_imported_basic() {
        let mut ring = RecentHashes::with_capacity(RECENT_TX_CAPACITY);
        let h1 = B256::repeat_byte(0x01);
        let h2 = B256::repeat_byte(0x02);

        assert!(!ring.contains(&h1));
        ring.mark(h1);
        assert!(ring.contains(&h1));
        assert!(!ring.contains(&h2));
        assert_consistent(&ring);
    }

    #[test]
    fn test_mark_imported_eviction() {
        let mut ring = RecentHashes::with_capacity(RECENT_TX_CAPACITY);
        for i in 0..RECENT_TX_CAPACITY {
            ring.mark(filler(i));
        }
        assert_eq!(ring.order.len(), RECENT_TX_CAPACITY);
        assert!(ring.contains(&filler(0)));

        let overflow = B256::repeat_byte(0xFF);
        ring.mark(overflow);
        assert!(!ring.contains(&filler(0)), "first hash should be evicted");
        assert!(ring.contains(&overflow));
        assert_eq!(ring.order.len(), RECENT_TX_CAPACITY);
        assert_eq!(ring.live.len(), RECENT_TX_CAPACITY);
        assert_consistent(&ring);
    }

    #[test]
    fn test_duplicate_insert_no_desync() {
        let mut ring = RecentHashes::with_capacity(RECENT_TX_CAPACITY);
        let h1 = B256::repeat_byte(0x01);

        ring.mark(h1);
        ring.mark(h1); // no-op
        assert_eq!(ring.order.len(), 1);
        assert_eq!(ring.live.len(), 1);
        assert!(ring.contains(&h1));
    }

    #[test]
    fn test_duplicate_survives_eviction_cycle() {
        // Regression: a double insert must not let the eviction of the first
        // copy remove the hash from the set prematurely.
        let mut ring = RecentHashes::with_capacity(RECENT_TX_CAPACITY);
        let target = B256::repeat_byte(0xAA);

        ring.mark(target);
        ring.mark(target); // no-op

        for i in 1..RECENT_TX_CAPACITY {
            ring.mark(filler(i));
        }

        ring.mark(B256::repeat_byte(0xFF));
        assert!(!ring.contains(&target), "target should be evicted cleanly");
        assert_eq!(ring.order.len(), RECENT_TX_CAPACITY);
        assert_eq!(
            ring.live.len(),
            RECENT_TX_CAPACITY,
            "set and order must stay in sync"
        );
        assert_consistent(&ring);
    }

    #[test]
    fn test_eviction_fifo_order() {
        let mut ring = RecentHashes::with_capacity(RECENT_TX_CAPACITY);

        let h1 = B256::repeat_byte(0x01);
        let h2 = B256::repeat_byte(0x02);
        let h3 = B256::repeat_byte(0x03);

        for i in 0..RECENT_TX_CAPACITY - 3 {
            ring.mark(filler(i + 100));
        }
        ring.mark(h1);
        ring.mark(h2);
        ring.mark(h3);

        // Overflow evicts the oldest filler entries, not h1/h2/h3.
        ring.mark(B256::repeat_byte(0xFF));
        assert!(ring.contains(&h1));
        assert!(ring.contains(&h2));
        assert!(ring.contains(&h3));
        assert!(ring.contains(&B256::repeat_byte(0xFF)));
    }

    /// An unmarked hash is gone at once; its stale queue entry does not
    /// evict a later re-mark of the same hash when it reaches the front.
    #[test]
    fn unmark_then_remark_survives_the_stale_entry() {
        let cap = 4;
        let mut ring = RecentHashes::with_capacity(cap);
        let target = B256::repeat_byte(0xAA);

        ring.mark(target);
        ring.unmark(&target);
        assert!(!ring.contains(&target));
        assert_consistent(&ring);
        ring.unmark(&target); // a second unmark is a no-op
        ring.unmark(&B256::repeat_byte(0x77)); // so is one of an unknown hash

        ring.mark(target); // re-marked: a new live entry behind the stale one
        assert!(ring.contains(&target));
        assert_eq!(ring.order.len(), 2);
        assert_consistent(&ring);

        // Push the stale entry out: the live re-mark must stay.
        ring.mark(filler(1));
        ring.mark(filler(2));
        ring.mark(filler(3)); // evicts the stale (target, 0)
        assert!(
            ring.contains(&target),
            "the stale entry evicted the live re-mark"
        );
        assert_consistent(&ring);

        // The live entry itself is evicted in FIFO order later.
        ring.mark(filler(4));
        assert!(!ring.contains(&target));
        assert_eq!(ring.live.len(), cap);
        assert_consistent(&ring);
    }

    /// Unmarking many hashes keeps the queue bounded and consistent.
    #[test]
    fn unmarks_keep_the_ring_bounded() {
        let cap = 16;
        let mut ring = RecentHashes::with_capacity(cap);
        for i in 0..1_000 {
            ring.mark(filler(i));
            if i % 3 == 0 {
                ring.unmark(&filler(i));
            }
            if i % 7 == 0 {
                ring.mark(filler(i)); // re-mark some unmarked ones
            }
            assert_consistent(&ring);
        }
        assert_eq!(ring.order.len(), cap);
    }

    #[test]
    fn refusal_reasons_label_eip7702_and_skip_already_known() {
        let h = B256::ZERO;
        let e7702 = |e| {
            PoolError::new(
                h,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(e)),
            )
        };
        assert_eq!(
            import_refusal_reason(&PoolError::new(h, PoolErrorKind::AlreadyImported)),
            None
        );
        assert_eq!(
            import_refusal_reason(&e7702(Eip7702PoolTransactionError::InflightTxLimitReached)),
            Some("eip7702_inflight_limit")
        );
        assert_eq!(
            import_refusal_reason(&e7702(
                Eip7702PoolTransactionError::OutOfOrderTxFromDelegated
            )),
            Some("eip7702_gapped_nonce")
        );
        assert_eq!(
            import_refusal_reason(&e7702(Eip7702PoolTransactionError::AuthorityReserved)),
            Some("eip7702_authority_reserved")
        );
        assert_eq!(
            import_refusal_reason(&PoolError::new(h, PoolErrorKind::ReplacementUnderpriced)),
            Some("other")
        );
        for (refusal, label) in [
            (
                Profile1Refusal::SelfSponsoredAuthorization,
                "p1_self_sponsored_authorization",
            ),
            (
                Profile1Refusal::LegacyWithoutChainId,
                "p1_legacy_without_chain_id",
            ),
            (Profile1Refusal::SenderWithCode, "p1_sender_with_code"),
        ] {
            let error = PoolError::new(
                h,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Other(Box::new(
                    refusal,
                ))),
            );
            assert_eq!(import_refusal_reason(&error), Some(label));
            assert!(!error.is_bad_transaction(), "no peer penalty: {label}");
        }
    }

    mod bridge {
        use super::*;
        use alloy_consensus::TxEip1559;
        use alloy_primitives::{Address, U256, keccak256};
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use reth_ethereum_primitives::{Transaction, TransactionSigned};
        use reth_transaction_pool::{
            CoinbaseTipOrdering, Pool, PoolConfig, TransactionOrigin, TransactionValidationOutcome,
            TransactionValidator, blobstore::InMemoryBlobStore, validate::ValidTransaction,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };

        /// Every sender is an EIP-7702 delegated account (when `delegated`)
        /// at the state nonce `nonce`, with an unlimited balance.
        #[derive(Clone, Debug)]
        struct StateValidator {
            delegated: bool,
            nonce: Arc<AtomicU64>,
            /// Applies the Profile-1 admission rule (`crate::p1_admission`).
            profile1: bool,
        }

        impl TransactionValidator for StateValidator {
            type Transaction = N42PooledTransaction;
            type Block = reth_ethereum_primitives::Block;

            async fn validate_transaction(
                &self,
                origin: TransactionOrigin,
                transaction: Self::Transaction,
            ) -> TransactionValidationOutcome<Self::Transaction> {
                let rules = crate::p1_admission::Rules {
                    profile1: self.profile1,
                    ..Default::default()
                };
                if let Err(error) = rules.check(&transaction) {
                    return TransactionValidationOutcome::Invalid(transaction, error);
                }
                TransactionValidationOutcome::Valid {
                    balance: U256::MAX,
                    state_nonce: self.nonce.load(Ordering::SeqCst),
                    // keccak(0xef0100 || target): a delegation designator.
                    bytecode_hash: self.delegated.then(|| {
                        let mut code = vec![0xef, 0x01, 0x00];
                        code.extend_from_slice(Address::repeat_byte(0x42).as_slice());
                        keccak256(code)
                    }),
                    transaction: ValidTransaction::Valid(transaction),
                    propagate: !matches!(origin, TransactionOrigin::Private),
                    authorities: None,
                }
            }
        }

        type TestPool =
            Pool<StateValidator, CoinbaseTipOrdering<N42PooledTransaction>, InMemoryBlobStore>;

        fn pool(delegated: bool) -> (TestPool, Arc<AtomicU64>) {
            pool_with(delegated, false)
        }

        fn pool_with(delegated: bool, profile1: bool) -> (TestPool, Arc<AtomicU64>) {
            let nonce = Arc::new(AtomicU64::new(0));
            let pool = Pool::new(
                StateValidator {
                    delegated,
                    nonce: nonce.clone(),
                    profile1,
                },
                CoinbaseTipOrdering::default(),
                InMemoryBlobStore::default(),
                PoolConfig::default().with_disabled_protocol_base_fee(),
            );
            (pool, nonce)
        }

        fn signed(key_byte: u8, nonce: u64) -> N42TxEnvelope {
            let key = secp256k1::Keypair::from_secret_key(
                &secp256k1::SecretKey::from_secret_bytes([key_byte; 32]).unwrap(),
            );
            let tx: TransactionSigned = reth_testing_utils::generators::sign_tx_with_key_pair(
                key,
                Transaction::Eip1559(TxEip1559 {
                    chain_id: 1144,
                    nonce,
                    gas_limit: 21_000,
                    max_fee_per_gas: 2_000_000_000,
                    max_priority_fee_per_gas: 1_000_000_000,
                    to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x99)),
                    ..Default::default()
                }),
            );
            tx.into()
        }

        fn pooled(tx: &N42TxEnvelope) -> N42PooledTransaction {
            N42PooledTransaction::try_from_consensus(tx.clone().try_into_recovered().unwrap())
                .unwrap()
        }

        fn bridge(pool: &TestPool) -> (TxPoolBridge<TestPool>, mpsc::Receiver<Vec<u8>>) {
            let (_import_tx, import_rx) = mpsc::channel(8);
            let (broadcast_tx, broadcast_rx) = mpsc::channel(8);
            (
                TxPoolBridge::new(pool.clone(), import_rx, broadcast_tx),
                broadcast_rx,
            )
        }

        fn pool_of(config: PoolConfig) -> TestPool {
            Pool::new(
                StateValidator {
                    delegated: false,
                    nonce: Arc::new(AtomicU64::new(0)),
                    profile1: true,
                },
                CoinbaseTipOrdering::default(),
                InMemoryBlobStore::default(),
                config.with_disabled_protocol_base_fee(),
            )
        }

        /// A burst no one reads the events of loses none of them: each
        /// transaction the pool takes is still named to the bridge.
        #[tokio::test]
        async fn a_burst_names_every_transaction_to_the_bridge() {
            const BURST: u64 = 3_000;
            let count = async |config: PoolConfig| {
                let pool = pool_of(config);
                let mut listener = pool.pending_transactions_listener();
                let txs = (0..BURST).map(|n| pooled(&signed(1, n))).collect();
                let results = pool.add_transactions(TransactionOrigin::Local, txs).await;
                assert!(results.iter().all(Result::is_ok));
                std::iter::from_fn(|| listener.try_recv().ok()).count() as u64
            };
            assert!(count(PoolConfig::default()).await < BURST);
            let ours = crate::pool::idc_pool_config(&PoolConfig::default(), true);
            assert_eq!(count(ours).await, BURST);
        }

        /// The limit per sender holds for transactions from RPC on Profile 1,
        /// and only for the sender that reached it.
        #[tokio::test]
        async fn the_limit_per_sender_holds_for_local_transactions() {
            for profile1 in [true, false] {
                let config = PoolConfig {
                    max_account_slots: 3,
                    ..crate::pool::idc_pool_config(&PoolConfig::default(), profile1)
                };
                let pool = pool_of(config);
                let add = async |key, nonce| {
                    pool.add_transaction(TransactionOrigin::Local, pooled(&signed(key, nonce)))
                        .await
                };
                for nonce in 0..3 {
                    add(1, nonce).await.unwrap();
                }
                let fourth = add(1, 3).await;
                assert_eq!(fourth.is_err(), profile1);
                if let Err(error) = fourth {
                    assert!(matches!(
                        error.kind,
                        PoolErrorKind::SpammerExceededCapacity(_)
                    ));
                }
                add(2, 0).await.unwrap();
            }
        }

        /// The pending events the pool emitted so far, fed to the bridge as
        /// its run loop would.
        async fn deliver_pending(
            bridge: &mut TxPoolBridge<TestPool>,
            listener: &mut mpsc::Receiver<B256>,
        ) -> Vec<B256> {
            let mut seen = Vec::new();
            while let Ok(hash) = listener.try_recv() {
                seen.push(hash);
                bridge.handle_pending_transaction(hash).await;
            }
            seen
        }

        fn broadcast(rx: &mut mpsc::Receiver<Vec<u8>>) -> Vec<B256> {
            let mut out = Vec::new();
            while let Ok(rlp) = rx.try_recv() {
                let tx: N42TxEnvelope = alloy_rlp::Decodable::decode(&mut rlp.as_slice()).unwrap();
                out.push(*tx.tx_hash());
            }
            out
        }

        fn refused_counter(recorder: &DebuggingRecorder, reason: &str) -> u64 {
            recorder
                .snapshotter()
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| match value {
                    DebugValue::Counter(n)
                        if key.key().name() == "n42_tx_import_refused_total"
                            && key
                                .key()
                                .labels()
                                .any(|l| l.key() == "reason" && l.value() == reason) =>
                    {
                        Some(n)
                    }
                    _ => None,
                })
                .unwrap_or(0)
        }

        /// B2 (mx7702): a delegated sender's second transaction arrives from
        /// the network while its first is in flight, and the pool refuses it
        /// (in-flight limit). After the first commits, the same transaction
        /// submitted locally is admitted, and the bridge broadcasts it.
        #[tokio::test]
        async fn a_refused_network_tx_resubmitted_locally_is_broadcast() {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (pool, state_nonce) = pool(true);
            let (mut bridge, mut out) = bridge(&pool);
            let mut listener = pool.pending_transactions_listener();

            let first = signed(0x21, 0);
            let second = signed(0x21, 1);
            pool.add_transaction(TransactionOrigin::Local, pooled(&first))
                .await
                .expect("the first transaction is in flight");
            assert_eq!(
                deliver_pending(&mut bridge, &mut listener).await,
                [*first.tx_hash()]
            );
            assert_eq!(
                broadcast(&mut out),
                [*first.tx_hash()],
                "a local transaction is broadcast"
            );

            // The second arrives from the network and is refused.
            bridge
                .handle_network_transactions(vec![alloy_rlp::encode(&second)])
                .await;
            assert!(
                !pool.contains(second.tx_hash()),
                "the in-flight limit refuses it"
            );
            assert!(
                !bridge.is_recently_imported(second.tx_hash()),
                "a refused network transaction is unmarked"
            );
            assert_eq!(refused_counter(&recorder, "eip7702_inflight_limit"), 1);

            // The first commits: it leaves the pool and the state nonce moves.
            pool.remove_transactions(vec![*first.tx_hash()]);
            state_nonce.store(1, Ordering::SeqCst);

            // The wallet resubmits the identical second transaction locally.
            pool.add_transaction(TransactionOrigin::Local, pooled(&second))
                .await
                .expect("admitted after the first committed");
            assert_eq!(
                deliver_pending(&mut bridge, &mut listener).await,
                [*second.tx_hash()]
            );
            assert_eq!(
                broadcast(&mut out),
                [*second.tx_hash()],
                "the resubmitted transaction is propagated"
            );
        }

        /// An accepted network transaction is not echoed back to the network,
        /// while a local one handled right after it is.
        #[tokio::test]
        async fn an_accepted_network_tx_is_not_echoed() {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (pool, _) = pool(false);
            let (mut bridge, mut out) = bridge(&pool);
            let mut listener = pool.pending_transactions_listener();

            let from_network = signed(0x31, 0);
            bridge
                .handle_network_transactions(vec![alloy_rlp::encode(&from_network)])
                .await;
            assert!(pool.contains(from_network.tx_hash()));
            assert!(bridge.is_recently_imported(from_network.tx_hash()));

            let local = signed(0x32, 0);
            pool.add_transaction(TransactionOrigin::Local, pooled(&local))
                .await
                .unwrap();
            assert_eq!(
                deliver_pending(&mut bridge, &mut listener).await,
                [*from_network.tx_hash(), *local.tx_hash()],
                "the pool announced both as pending"
            );
            assert_eq!(
                broadcast(&mut out),
                [*local.tx_hash()],
                "only the local one goes out"
            );

            // The same network transaction again: already pooled, skipped
            // before the import, still marked, nothing counted.
            bridge
                .handle_network_transactions(vec![alloy_rlp::encode(&from_network)])
                .await;
            assert!(bridge.is_recently_imported(from_network.tx_hash()));
            assert_eq!(refused_counter(&recorder, "other"), 0);
        }

        /// A batch with one accepted and one refused transaction: only the
        /// refused one is unmarked.
        #[tokio::test]
        async fn only_the_refused_hashes_of_a_batch_are_unmarked() {
            let (pool, _) = pool(true);
            let (mut bridge, _out) = bridge(&pool);
            let first = signed(0x41, 0);
            let second = signed(0x41, 1);
            bridge
                .handle_network_transactions(vec![
                    alloy_rlp::encode(&first),
                    alloy_rlp::encode(&second),
                ])
                .await;
            assert!(pool.contains(first.tx_hash()));
            assert!(!pool.contains(second.tx_hash()));
            assert!(bridge.is_recently_imported(first.tx_hash()));
            assert!(!bridge.is_recently_imported(second.tx_hash()));
        }

        /// A type-4 transaction from `key_byte` whose only authorization is
        /// signed by `authority_byte`.
        fn type4(key_byte: u8, authority_byte: u8) -> N42TxEnvelope {
            use alloy_eips::eip7702::Authorization;
            let auth = Authorization {
                chain_id: U256::from(1144),
                address: Address::repeat_byte(0x42),
                nonce: 1,
            };
            let signature = reth_primitives_traits::crypto::secp256k1::sign_message(
                B256::repeat_byte(authority_byte),
                auth.signature_hash(),
            )
            .unwrap();
            let key = secp256k1::Keypair::from_secret_key(
                &secp256k1::SecretKey::from_secret_bytes([key_byte; 32]).unwrap(),
            );
            let tx: TransactionSigned = reth_testing_utils::generators::sign_tx_with_key_pair(
                key,
                Transaction::Eip7702(alloy_consensus::TxEip7702 {
                    chain_id: 1144,
                    nonce: 0,
                    gas_limit: 100_000,
                    max_fee_per_gas: 2_000_000_000,
                    max_priority_fee_per_gas: 1_000_000_000,
                    to: Address::repeat_byte(0x99),
                    authorization_list: vec![auth.into_signed(signature)],
                    ..Default::default()
                }),
            );
            tx.into()
        }

        /// P1_INCLUDABILITY section 5.1: a self-sponsored authorization
        /// arriving from the network is refused, counted under its own
        /// reason, unmarked and never relayed; a sponsored one is admitted.
        #[tokio::test]
        async fn a_self_sponsored_network_tx_is_dropped_and_counted() {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (pool, _) = pool_with(false, true);
            let (mut bridge, mut out) = bridge(&pool);
            let mut listener = pool.pending_transactions_listener();

            let own = type4(0x51, 0x51);
            let sponsored = type4(0x52, 0x53);
            bridge
                .handle_network_transactions(vec![
                    alloy_rlp::encode(&own),
                    alloy_rlp::encode(&sponsored),
                ])
                .await;
            assert!(!pool.contains(own.tx_hash()));
            assert!(pool.contains(sponsored.tx_hash()));
            assert!(!bridge.is_recently_imported(own.tx_hash()));
            assert_eq!(
                refused_counter(&recorder, "p1_self_sponsored_authorization"),
                1
            );
            assert_eq!(refused_counter(&recorder, "other"), 0);
            assert_eq!(
                deliver_pending(&mut bridge, &mut listener).await,
                [*sponsored.tx_hash()],
                "the refused transaction raises no pending event"
            );
            assert!(broadcast(&mut out).is_empty(), "nothing is relayed");
        }
    }
}
