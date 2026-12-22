use alloy_eips::Decodable2718;
use alloy_primitives::Bytes;
use alloy_rpc_types_engine::ExecutionData;
use n42_tx_types::{AltSigSenderCache, N42Primitives, N42TxEnvelope, N42TxType, Receipt};
use reth_chainspec::ChainSpec;
use reth_evm::{
    ConfigureEngineEvm, ConfigureEvm, EvmEnvFor, ExecutableTxIterator, ExecutionCtxFor,
    ReceiptBuilder, ReceiptBuilderCtx, SenderRecoveryCache,
};
use reth_evm_ethereum::{
    EthBlockAssembler, EthBlockExecutionCtx, EthBlockExecutorFactory, EthEvmConfig, EvmFactory,
};
use reth_primitives_traits::{
    BlockTy, HeaderTy, Recovered, SealedBlock, SealedHeader, SignedTransaction,
};
use reth_storage_errors::any::AnyError;
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{evm_factory::N42EvmFactory, restored_slots::TrackingBlockExecutorFactory};

/// The Ethereum EVM configuration the header and payload environments are
/// taken from. Those depend only on the header and the chain spec, never on
/// the transaction type, so they are shared with Ethereum unchanged.
type InnerConfig = EthEvmConfig<ChainSpec, N42EvmFactory>;

/// Receipts for N42 transactions: Ethereum's receipt shape with the N42 type
/// byte, so a 0x50 transaction's receipt reports type 0x50.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct N42ReceiptBuilder;

impl ReceiptBuilder for N42ReceiptBuilder {
    type Transaction = N42TxEnvelope;
    type Receipt = Receipt;

    fn build_receipt<T: evm2::EvmTypes>(
        &self,
        ctx: ReceiptBuilderCtx<N42TxType, evm2::TxResult<T>>,
    ) -> Self::Receipt {
        let ReceiptBuilderCtx {
            tx_type,
            result,
            cumulative_gas_used,
        } = ctx;
        Receipt {
            tx_type,
            success: result.status,
            cumulative_gas_used,
            logs: result.logs,
        }
    }
}

/// The block executor factory over N42 transactions and receipts.
pub type N42BlockExecutorFactory =
    EthBlockExecutorFactory<N42ReceiptBuilder, ChainSpec, N42EvmFactory>;

/// N42 EVM configuration over [`N42Primitives`].
///
/// Header and payload environments delegate to the Ethereum configuration.
/// Blocks are executed by an Ethereum block executor whose receipt builder
/// knows the N42 type byte, and every block executor is wrapped by
/// [`TrackingBlockExecutorFactory`] so the slots a block changes and restores
/// are recorded for the QMDB root job (see `restored_slots`).
#[derive(Debug, Clone)]
pub struct N42EvmConfig {
    /// Ethereum configuration used for the header/payload environments and
    /// for the shared secp256k1 sender-recovery cache.
    inner: InnerConfig,
    /// The block executor factory, watched for restored slots.
    factory: TrackingBlockExecutorFactory<N42BlockExecutorFactory>,
    /// Assembles blocks of N42 transactions.
    assembler: EthBlockAssembler<ChainSpec>,
    /// The factory, for the spec raise of [`Self::amsterdam_execution_at`].
    evm_factory: N42EvmFactory,
    /// Profile 1 (AM1): from this time on blocks execute under evm2's
    /// Amsterdam rules, while reth's Amsterdam hardfork stays off in the chain
    /// spec. See [`profile1_amsterdam_execution_at`].
    amsterdam_execution_at: Option<u64>,
}

/// Profile 1 (mixed production standard AM1): `config.amsterdamTime` of a
/// Profile-1 genesis switches on exactly the Amsterdam execution set of
/// n42-rs `docs/GLAMSTERDAM_EXECUTION_PARITY.md`: evm2's
/// [`SpecId::AMSTERDAM`](evm2::SpecId::AMSTERDAM) version (its gas table,
/// EIP-8037 state gas and the 2^32-1 transaction gas cap, EIP-2780 intrinsic
/// gas, EIP-7623/7976 floor, EIP-7981, EIP-8038, EIP-7708 transfer logs,
/// EIP-7778, EIP-7954 code and initcode caps, EIP-8246, EIP-8024, EIP-7843
/// SLOTNUM = the block number). The chain spec built for a Profile-1 genesis
/// carries no reth Amsterdam hardfork
/// (`n42_chainspec::profile1::profile1_chain_spec`), so what reth and evm2
/// gate on the chain spec's Amsterdam stays off: the EIP-7928 block access
/// list (builder and payload validator) and the EIP-8282 end-of-block
/// builder-request calls (the latter not by evm2, which gates them on its
/// spec alone: the executor factory turns them off on every native chain, see
/// [`eip8282_builder_requests_active`]). EIP-7997 is in neither client.
pub fn profile1_amsterdam_execution_at<C: reth_chainspec::EthChainSpec + ?Sized>(
    chain_spec: &C,
) -> Option<u64> {
    let genesis = chain_spec.genesis();
    if !n42_chainspec::profile1::genesis_declares_profile(genesis) {
        return None;
    }
    genesis.config.amsterdam_time
}

/// Whether blocks of the chain with `genesis` make the EIP-8282
/// builder-request system calls at their end (from Amsterdam on, as evm2
/// decides): only on a chain that is not N42-native.
///
/// This is gov5's rule (`UsesEIP8282BuilderRequests(time)` = Glamsterdam and
/// not `IsN42Native`) and the mixed production standard's D2 ("no EIP-8282
/// calls"). n42-rs main gates them the same way
/// (`engine-types/src/n42_evm.rs`), so all three clients make no EIP-8282
/// calls on an N42-native chain. evm2 (rev 66687c18) gates the two calls on
/// its spec alone, and Profile 1 runs the Amsterdam spec from
/// `amsterdamTime` (AM1), so without the gate n42-26 calls both predeploy
/// addresses at the end of every such block. They have no code on N42 chains (some test geneses carry them;
/// the calls stay off either way), but anyone can deploy it (the
/// predeploys are deployable by Nick's method, and native chains admit
/// pre-EIP-155 transactions); from then on a node making the calls diverges
/// from gov5. An Ethereum-compatible chain (not native) keeps the calls
/// whenever its spec schedules Amsterdam. The switch is the vendored evm2
/// repair `EthBlockExecutor::set_eip8282_builder_requests`
/// (`vendor/dependency-repairs/evm2-66687c18`), set per executor by
/// `TrackingBlockExecutorFactory::create_executor`.
pub fn eip8282_builder_requests_active(genesis: &alloy_genesis::Genesis) -> bool {
    !n42_chainspec::native::is_n42_native(genesis)
}

/// Whether EVMs of the chain with `genesis` carry the N42 randomness
/// precompile at `0x0302`: on every chain but a Profile-1 one.
///
/// Profile 1 (gov5 interop, chain 94 and the mixed devnets) has nothing at
/// `0x0302` in gov5 or n42-rs, so there it is an ordinary account in every
/// respect: not in the precompile set, not pre-warmed (EIP-2929), no special
/// gas, and not a precompile to any check that asks the EVM's precompile set
/// (the transfer fast path, EIP-7702 delegation, access lists, tracing, gas
/// estimation). N42-native chains keep the precompile.
pub fn randomness_precompile_active(genesis: &alloy_genesis::Genesis) -> bool {
    !n42_chainspec::profile1::genesis_declares_profile(genesis)
}

impl N42EvmConfig {
    /// Creates a new N42 EVM configuration from a chain spec.
    pub fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self::with_evm_factory(chain_spec, N42EvmFactory::from_env())
    }

    /// Configure the transaction executor while retaining block-level system calls,
    /// receipts, withdrawals and restored-slot tracking.
    ///
    /// On a Profile-1 chain spec the factory loses the N42 randomness
    /// precompile ([`randomness_precompile_active`]), whatever it was given:
    /// every EVM, executor, builder and RPC call made from this configuration
    /// then has exactly evm2's `Precompiles::base(spec)`.
    pub fn with_evm_factory(chain_spec: Arc<ChainSpec>, evm_factory: N42EvmFactory) -> Self {
        let evm_factory = if randomness_precompile_active(chain_spec.genesis()) {
            evm_factory
        } else {
            evm_factory.without_randomness_precompile()
        };
        let inner = EthEvmConfig::new_with_evm_factory(chain_spec.clone(), evm_factory.clone());
        // A gov5 root rule's activation time in the genesis `config`, a
        // number or decimal text.
        let rule_time = |key: &str| {
            let value = chain_spec.genesis().config.extra_fields.get(key)?;
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        };
        let (unchanged_account_no_op_time, storage_net_change_time) =
            (rule_time("unchangedAccountNoOpTime"), rule_time("storageNetChangeTime"));
        let factory =
            TrackingBlockExecutorFactory::new(EthBlockExecutorFactory::new_with_receipt_builder(
                N42ReceiptBuilder,
                chain_spec.clone(),
                evm_factory.clone(),
            ))
            .with_gov5_root_rules(unchanged_account_no_op_time, storage_net_change_time);
        let amsterdam_execution_at = profile1_amsterdam_execution_at(&chain_spec);
        Self {
            inner,
            factory,
            assembler: EthBlockAssembler::new(chain_spec),
            evm_factory,
            amsterdam_execution_at,
        }
    }

    /// Whether a block at `timestamp` executes under the Amsterdam rules
    /// while the chain spec schedules no reth Amsterdam (Profile 1, AM1).
    pub fn amsterdam_execution_active_at(&self, timestamp: u64) -> bool {
        self.amsterdam_execution_at
            .is_some_and(|at| timestamp >= at)
    }

    /// Raises an environment to evm2's Amsterdam version for a block under
    /// the Profile-1 Amsterdam execution, with SLOTNUM = `slot` (EIP-7843;
    /// a Profile-1 header's slot number is its block number, B10).
    fn raise_to_amsterdam(
        &self,
        mut env: EvmEnvFor<Self>,
        timestamp: u64,
        slot: u64,
    ) -> EvmEnvFor<Self> {
        if !self.amsterdam_execution_active_at(timestamp) {
            return env;
        }
        if !env.spec.enables(evm2::SpecId::AMSTERDAM) {
            let max_blobs_per_tx = env.version.max_blobs_per_tx;
            let chain_id = self.chain_spec().chain.id();
            env.spec = self.evm_factory.spec_id(evm2::SpecId::AMSTERDAM);
            env.version = self
                .evm_factory
                .version(evm2::SpecId::AMSTERDAM, chain_id);
            env.version.max_blobs_per_tx = max_blobs_per_tx;
        }
        env.block.slot_num = alloy_primitives::U256::from(slot);
        env
    }

    /// Returns a reference to the inner Ethereum configuration.
    pub fn inner(&self) -> &InnerConfig {
        &self.inner
    }

    /// Shares verified secp256k1 sender recovery results with transaction ingress.
    pub fn with_sender_recovery_cache(mut self, cache: SenderRecoveryCache) -> Self {
        self.inner = self.inner.with_sender_recovery_cache(cache);
        self
    }

    /// Returns the chain spec.
    pub fn chain_spec(&self) -> &Arc<ChainSpec> {
        self.inner.chain_spec()
    }
}

impl ConfigureEvm for N42EvmConfig {
    type Primitives = N42Primitives;
    type Error = <InnerConfig as ConfigureEvm>::Error;
    type NextBlockEnvCtx = <InnerConfig as ConfigureEvm>::NextBlockEnvCtx;
    type BlockExecutorFactory = TrackingBlockExecutorFactory<N42BlockExecutorFactory>;
    type BlockAssembler = EthBlockAssembler<ChainSpec>;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.assembler
    }

    fn evm_env(&self, header: &HeaderTy<Self::Primitives>) -> Result<EvmEnvFor<Self>, Self::Error> {
        let env = self.inner.evm_env(header)?;
        Ok(self.raise_to_amsterdam(
            env,
            header.timestamp,
            header.slot_number.unwrap_or(header.number),
        ))
    }

    fn next_evm_env(
        &self,
        parent: &HeaderTy<Self::Primitives>,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        let env = self.inner.next_evm_env(parent, attributes)?;
        let number = parent.number.saturating_add(1);
        Ok(self.raise_to_amsterdam(
            env,
            attributes.timestamp,
            attributes.slot_number.unwrap_or(number),
        ))
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<BlockTy<Self::Primitives>>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>
    where
        Self: 'a,
    {
        // Mirrors the Ethereum context; only the body's transaction type differs.
        Ok(EthBlockExecutionCtx {
            tx_count_hint: Some(block.transaction_count()),
            parent_hash: block.header().parent_hash,
            parent_beacon_block_root: block.header().parent_beacon_block_root,
            ommers: &block.body().ommers,
            withdrawals: block
                .body()
                .withdrawals
                .as_ref()
                .map(|w| Cow::Borrowed(w.as_slice())),
            extra_data: block.header().extra_data.clone(),
            slot_number: block.header().slot_number,
        })
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<HeaderTy<Self::Primitives>>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        self.inner.context_for_next_block(parent, attributes)
    }
}

impl ConfigureEngineEvm<ExecutionData> for N42EvmConfig {
    fn evm_env_for_payload(&self, payload: &ExecutionData) -> Result<EvmEnvFor<Self>, Self::Error> {
        let env = self.inner.evm_env_for_payload(payload)?;
        let slot = payload
            .payload
            .as_v4()
            .map_or(payload.payload.block_number(), |v4| v4.slot_number);
        Ok(self.raise_to_amsterdam(env, payload.payload.timestamp(), slot))
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a ExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        self.inner.context_for_payload(payload)
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &ExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        // Published once per payload: a registry lookup per transaction costs
        // more than the sender lookup it counts.
        for (outcome, count) in [
            ("hit", &SENDER_HIT),
            ("frame", &SENDER_FRAME),
            ("miss", &SENDER_MISS),
        ] {
            metrics::counter!("n42_alt_sig_payload_sender_total", "cache" => outcome)
                .absolute(count.load(Ordering::Relaxed));
        }
        for (outcome, count) in [
            ("hit", &ETH_SENDER_HIT),
            ("miss", &ETH_SENDER_MISS),
            ("frame", &ETH_SENDER_FRAME),
        ] {
            metrics::counter!("n42_secp256k1_payload_sender_total", "cache" => outcome)
                .absolute(count.load(Ordering::Relaxed));
        }
        let txs = payload.payload.transactions().clone();
        let convert = self.payload_transaction_converter();
        Ok((txs, convert))
    }
}

impl N42EvmConfig {
    /// Decodes one payload transaction and gives it its sender, from the
    /// caches the node's admission filled where they hold it.
    fn payload_transaction_converter(
        &self,
    ) -> impl Fn(Bytes) -> Result<Recovered<N42TxEnvelope>, AnyError> + Clone + Send + Sync + 'static
    {
        let sender_recovery_cache = self.inner.sender_recovery_cache.clone();
        move |tx: Bytes| {
            let (tx, source) = recover_payload_transaction(sender_recovery_cache.as_ref(), &tx)?;
            if let Some(source) = source {
                source.counter().fetch_add(1, Ordering::Relaxed);
            }
            Ok(tx)
        }
    }

    /// The payload's transactions decoded, with their senders, as the engine
    /// converts them: a sender found here is in the cache the engine's own
    /// conversion of the same payload reads.
    pub fn recover_payload_transactions(
        &self,
        payload: &ExecutionData,
    ) -> Result<(Vec<N42TxEnvelope>, Vec<alloy_primitives::Address>), AnyError> {
        self.recover_raw_transactions(payload.payload.transactions())
    }

    /// [`Self::recover_payload_transactions`] of a transaction list that may
    /// not have its block yet.
    pub fn recover_raw_transactions(
        &self,
        raw: &[Bytes],
    ) -> Result<(Vec<N42TxEnvelope>, Vec<alloy_primitives::Address>), AnyError> {
        use rayon::prelude::*;
        let cache = self.inner.sender_recovery_cache.as_ref();
        // Decoded from the payload's own bytes: a clone of each would count
        // a reference on a buffer the transactions may all share, from every
        // worker at once. Each lands in its own place of the result, and the
        // senders' sources are counted once for the payload, not once per
        // transaction on counters every worker writes.
        let recovered: Vec<_> = if n42_secp256k1_x8::knob_enabled() {
            recover_payload_transactions_x8(cache, raw)
        } else {
            raw.par_iter().map(|tx| recover_payload_transaction(cache, tx)).collect()
        };
        let (transactions, senders, sources) = if parallel_split_enabled() {
            split_recovered_parallel(recovered)?
        } else {
            split_recovered(recovered)?
        };
        for (source, count) in [
            SenderSource::Hit,
            SenderSource::Frame,
            SenderSource::Miss,
            SenderSource::EthHit,
            SenderSource::EthMiss,
            SenderSource::EthFrame,
        ]
        .into_iter()
        .zip(sources)
        {
            if count > 0 {
                source.counter().fetch_add(count, Ordering::Relaxed);
            }
        }
        Ok((transactions, senders))
    }
}

/// One payload transaction with its sender and the sender's source.
type RecoveredPayloadTx = Result<(Recovered<N42TxEnvelope>, Option<SenderSource>), AnyError>;

/// A payload's transactions, their senders, and how many senders each
/// [`SenderSource`] gave.
type SplitRecovered = (Vec<N42TxEnvelope>, Vec<alloy_primitives::Address>, [u64; 6]);

/// `N42_RECOVER_SPLIT_PARALLEL=1` (perf, default off): transactions and
/// senders of a payload are moved apart on the worker pool. The result is the
/// same; one thread takes ~24 ms for 190,000 transactions.
fn parallel_split_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("N42_RECOVER_SPLIT_PARALLEL").is_ok_and(|v| v == "1"))
}

fn split_recovered(recovered: Vec<RecoveredPayloadTx>) -> Result<SplitRecovered, AnyError> {
    let (mut transactions, mut senders) =
        (Vec::with_capacity(recovered.len()), Vec::with_capacity(recovered.len()));
    let mut sources = [0u64; 6];
    for recovered in recovered {
        let (tx, source) = recovered?;
        if let Some(source) = source {
            sources[source as usize] += 1;
        }
        let (tx, sender) = tx.into_parts();
        transactions.push(tx);
        senders.push(sender);
    }
    Ok((transactions, senders, sources))
}

/// [`split_recovered`] on the worker pool; the first failure in block order
/// is the one returned.
fn split_recovered_parallel(
    mut recovered: Vec<RecoveredPayloadTx>,
) -> Result<SplitRecovered, AnyError> {
    use rayon::prelude::*;
    if let Some(failed) = recovered.par_iter().position_first(Result::is_err) {
        recovered.swap_remove(failed)?;
        unreachable!("the entry at `failed` is an error");
    }
    let sources = recovered
        .par_iter()
        .fold(
            || [0u64; 6],
            |mut counts, entry| {
                if let Ok((_, Some(source))) = entry {
                    counts[*source as usize] += 1;
                }
                counts
            },
        )
        .reduce(|| [0u64; 6], |a, b| std::array::from_fn(|i| a[i] + b[i]));
    let (mut transactions, mut senders) = (Vec::new(), Vec::new());
    recovered
        .into_par_iter()
        .map(|entry| entry.expect("failures were returned above").0.into_parts())
        .unzip_into_vecs(&mut transactions, &mut senders);
    Ok((transactions, senders, sources))
}

/// X1 (perf, `N42_SECP_X8=1`, default off): the payload's transactions with
/// their senders, as `recover_payload_transaction` gives them, but Ethereum
/// senders missing from the cache are recovered in batches by rs's AVX-512
/// IFMA kernel (EIP-2 rule applied). A lane the kernel rejects is recovered
/// again by `try_recover`, so a failure carries the same error. 0x50
/// transactions keep their own path.
fn recover_payload_transactions_x8(
    cache: Option<&SenderRecoveryCache>,
    raw: &[Bytes],
) -> Vec<RecoveredPayloadTx> {
    use rayon::prelude::*;
    // Decoded once; 0x50 transactions are handled whole by the existing path.
    // `None` for 0x50; an Ethereum transaction with its cached sender, if any.
    type Decoded = Result<
        Option<(
            N42TxEnvelope,
            Option<(alloy_primitives::Address, SenderSource)>,
        )>,
        AnyError,
    >;
    let mut decoded: Vec<Decoded> = raw
        .par_iter()
        .map(|bytes| {
            let tx = N42TxEnvelope::decode_2718_exact(bytes).map_err(AnyError::new)?;
            Ok(match &tx {
                N42TxEnvelope::Eth(_) => Some((tx, None)),
                N42TxEnvelope::AltSig(_) => None,
            })
        })
        .collect();
    // Senders of transactions in frames this node holds: one store lookup
    // for the block (one lock), not one per transaction.
    if n42_tx_types::frame_ref_blocks_enabled() {
        use alloy_consensus::transaction::TxHashRef;
        // Parallel: the hash is computed on first use (keccak of each
        // transaction), ~0.5 us each, ~95 ms for a full block on one thread.
        let (indices, hashes): (Vec<usize>, Vec<alloy_primitives::B256>) = decoded
            .par_iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                Ok(Some((tx, None))) => Some((index, *tx.tx_hash())),
                _ => None,
            })
            .unzip();
        let held = n42_tx_types::FrameStore::global()
            .senders_of_all(&hashes, rayon::current_num_threads().clamp(1, 16));
        for (index, sender) in indices.into_iter().zip(held) {
            if let (Some(sender), Ok(Some((_, found)))) = (sender, &mut decoded[index]) {
                *found = Some((sender, SenderSource::EthFrame));
            }
        }
    }
    if let Some(cache) = cache {
        decoded.par_iter_mut().for_each(|entry| {
            if let Ok(Some((tx, found @ None))) = entry
                && let Some(sender) =
                    cache.get(alloy_consensus::transaction::TxHashRef::tx_hash(tx))
            {
                *found = Some((sender, SenderSource::EthHit));
            }
        });
    }
    let misses: Vec<usize> = decoded
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches!(entry, Ok(Some((_, None)))).then_some(index))
        .collect();
    let recovered: Vec<(usize, Result<alloy_primitives::Address, AnyError>)> = misses
        .par_chunks(n42_secp256k1_x8::KERNEL_BATCH)
        .flat_map_iter(|chunk| {
            let txs: Vec<&N42TxEnvelope> = chunk
                .iter()
                .map(|&index| match &decoded[index] {
                    Ok(Some((tx, _))) => tx,
                    _ => unreachable!("misses are decoded Ethereum transactions"),
                })
                .collect();
            let inputs: Vec<_> = txs
                .iter()
                .map(|tx| {
                    let N42TxEnvelope::Eth(eth) = tx else {
                        unreachable!("misses are Ethereum transactions")
                    };
                    let sig = eth.signature();
                    n42_secp256k1_x8::RecoverInput::new(
                        eth.signature_hash().0,
                        sig.r().to_be_bytes::<32>(),
                        sig.s().to_be_bytes::<32>(),
                        u8::from(sig.v()),
                    )
                })
                .collect();
            let results = n42_secp256k1_x8::recover_addresses_eip2(&inputs);
            chunk
                .iter()
                .zip(txs)
                .zip(results)
                .map(|((&index, tx), result)| {
                    let sender = match result {
                        Ok(sender) => Ok(sender),
                        Err(_) => tx.try_recover().map_err(AnyError::new),
                    };
                    if let (Ok(sender), Some(cache)) = (&sender, cache) {
                        let sender = *sender;
                        let _ = cache.recover_with(tx, |_| Ok(sender));
                    }
                    (index, sender)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    if recovered.is_empty() {
        // Every Ethereum sender was held or cached (the data-ahead case).
        return decoded
            .into_par_iter()
            .enumerate()
            .map(|(index, entry)| match entry? {
                Some((tx, Some((sender, source)))) => Ok((tx.with_signer(sender), Some(source))),
                Some((_, None)) => unreachable!("no misses"),
                None => recover_payload_transaction(cache, &raw[index]),
            })
            .collect();
    }
    // Each miss's result at its own place, so the assembly runs in parallel.
    let mut by_index: Vec<Option<Result<alloy_primitives::Address, AnyError>>> =
        (0..decoded.len()).map(|_| None).collect();
    for (index, sender) in recovered {
        by_index[index] = Some(sender);
    }
    decoded
        .into_par_iter()
        .zip(by_index)
        .enumerate()
        .map(|(index, (entry, miss))| match entry? {
            Some((tx, Some((sender, source)))) => Ok((tx.with_signer(sender), Some(source))),
            Some((tx, None)) => {
                let sender = miss.expect("one result per miss")?;
                Ok((tx.with_signer(sender), Some(SenderSource::EthMiss)))
            }
            None => recover_payload_transaction(cache, &raw[index]),
        })
        .collect()
}

/// A secp256k1 transaction's sender from a frame this node holds, when
/// blocks travel as frame references (track B data ahead): only this node's
/// own recovery files senders there, under the hash it computed.
fn held_eth_sender(tx: &N42TxEnvelope) -> Option<alloy_primitives::Address> {
    use alloy_consensus::transaction::TxHashRef;
    if !n42_tx_types::frame_ref_blocks_enabled() {
        return None;
    }
    n42_tx_types::FrameStore::global().sender_of(tx.tx_hash())
}

/// Where a payload transaction's sender came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SenderSource {
    /// 0x50: the admission cache.
    Hit = 0,
    /// 0x50: a frame this node holds.
    Frame = 1,
    /// 0x50: verified here.
    Miss = 2,
    /// secp256k1: reth's shared sender cache.
    EthHit = 3,
    /// secp256k1: recovered here.
    EthMiss = 4,
    /// secp256k1: a frame this node recovered at receipt.
    EthFrame = 5,
}

impl SenderSource {
    fn counter(self) -> &'static AtomicU64 {
        match self {
            Self::Hit => &SENDER_HIT,
            Self::Frame => &SENDER_FRAME,
            Self::Miss => &SENDER_MISS,
            Self::EthHit => &ETH_SENDER_HIT,
            Self::EthMiss => &ETH_SENDER_MISS,
            Self::EthFrame => &ETH_SENDER_FRAME,
        }
    }
}

/// One payload transaction decoded from its bytes with its sender, and where
/// a 0x50 transaction's sender came from.
fn recover_payload_transaction(
    sender_recovery_cache: Option<&SenderRecoveryCache>,
    tx: &[u8],
) -> Result<(Recovered<N42TxEnvelope>, Option<SenderSource>), AnyError> {
    let tx = N42TxEnvelope::decode_2718_exact(tx).map_err(AnyError::new)?;
    let (signer, source) = match &tx {
        // Ed25519 senders verified at admission are reused; anything
        // else is verified here and remembered.
        N42TxEnvelope::AltSig(alt) => {
            let cache = AltSigSenderCache::global();
            match cache.get(alt.hash()) {
                Some(sender) => (Ok(sender), Some(SenderSource::Hit)),
                None => {
                    // The cache drops entries under load; a frame this
                    // node admitted and still holds has the sender too.
                    let held = n42_tx_types::frame_ref_blocks_enabled()
                        .then(|| n42_tx_types::FrameStore::global().sender_of(alt.hash()))
                        .flatten();
                    if let Some(sender) = held {
                        (Ok(sender), Some(SenderSource::Frame))
                    } else {
                        (
                            tx.try_recover().inspect(|sender| cache.insert(*alt.hash(), *sender)),
                            Some(SenderSource::Miss),
                        )
                    }
                }
            }
        }
        // Track B data ahead: a frame this node recovered at receipt files
        // the sender under the hash it computed itself.
        N42TxEnvelope::Eth(_) if let Some(sender) = held_eth_sender(&tx) => {
            (Ok(sender), Some(SenderSource::EthFrame))
        }
        N42TxEnvelope::Eth(_) => match sender_recovery_cache {
            Some(cache) => {
                // The closure runs only on a miss.
                let mut recovered = false;
                let signer = cache.recover_with(&tx, |tx| {
                    recovered = true;
                    tx.try_recover()
                });
                let source = if recovered { SenderSource::EthMiss } else { SenderSource::EthHit };
                (signer, Some(source))
            }
            None => (tx.try_recover(), Some(SenderSource::EthMiss)),
        },
    };
    let signer = signer.map_err(AnyError::new)?;
    Ok((tx.with_signer(signer), source))
}

/// Where the senders of 0x50 payload transactions came from, since start.
static SENDER_HIT: AtomicU64 = AtomicU64::new(0);
static SENDER_FRAME: AtomicU64 = AtomicU64::new(0);
static SENDER_MISS: AtomicU64 = AtomicU64::new(0);
/// Where the senders of secp256k1 payload transactions came from, since start.
static ETH_SENDER_HIT: AtomicU64 = AtomicU64::new(0);
static ETH_SENDER_MISS: AtomicU64 = AtomicU64::new(0);
/// secp256k1 senders taken from a frame this node recovered at receipt.
static ETH_SENDER_FRAME: AtomicU64 = AtomicU64::new(0);

/// secp256k1 payload senders taken from held frames since start (track B
/// data ahead).
pub fn eth_frame_senders() -> u64 {
    ETH_SENDER_FRAME.load(Ordering::Relaxed)
}

/// Process-wide counts of where payload conversion (the engine's, and the
/// follower import's) found transaction senders, since start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PayloadSenderCounts {
    /// Found in a cache (secp256k1 shared cache, 0x50 admission cache or a
    /// held frame).
    pub hits: u64,
    /// Verified during the conversion.
    pub misses: u64,
}

impl PayloadSenderCounts {
    /// The counts now.
    pub fn now() -> Self {
        Self {
            hits: ETH_SENDER_HIT.load(Ordering::Relaxed)
                + ETH_SENDER_FRAME.load(Ordering::Relaxed)
                + SENDER_HIT.load(Ordering::Relaxed)
                + SENDER_FRAME.load(Ordering::Relaxed),
            misses: ETH_SENDER_MISS.load(Ordering::Relaxed) + SENDER_MISS.load(Ordering::Relaxed),
        }
    }

    /// The counts since `earlier`.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            hits: self.hits.saturating_sub(earlier.hits),
            misses: self.misses.saturating_sub(earlier.misses),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Block, BlockBody, Header, TxLegacy};
    use alloy_primitives::{B256, Signature, U256};
    use n42_chainspec::{N42_CHAIN_ID, n42_dev_chainspec};
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use reth_evm::{ConvertTx, ExecutableTxTuple};

    fn payload(transactions: Vec<TransactionSigned>) -> ExecutionData {
        let block = Block {
            header: Header::default(),
            body: BlockBody {
                transactions,
                ..Default::default()
            },
        };
        ExecutionData::from_block_unchecked(B256::ZERO, &block)
    }

    /// A full block's payload recovery, timed: `N42_BENCH_TXS` 0x50
    /// transfers (95,238 by default) whose senders the admission cache holds,
    /// once as slices of one buffer and once as a buffer each.
    ///
    /// `N42_ALTSIG_SENDER_CACHE=4194304 cargo test --release -p n42-execution --lib payload_recovery_of_a_full_block -- --ignored --nocapture`
    #[test]
    #[ignore = "timing run, not a check"]
    fn payload_recovery_of_a_full_block() {
        use alloy_eips::eip2718::Encodable2718;
        use alloy_primitives::{Address, Bytes};
        let count: u64 =
            std::env::var("N42_BENCH_TXS").ok().and_then(|v| v.parse().ok()).unwrap_or(95_238);
        let cache = AltSigSenderCache::global();
        let mut buffer = Vec::new();
        let mut bounds = Vec::new();
        for i in 0..count {
            let mut seed = [0x42u8; 32];
            seed[..8].copy_from_slice(&i.to_be_bytes());
            let key = ed25519_dalek::SigningKey::from_bytes(&seed);
            let tx = n42_tx_types::TxAltSig {
                    chain_id: N42_CHAIN_ID,
                    nonce: 0,
                    max_priority_fee_per_gas: 1,
                    max_fee_per_gas: 100,
                    gas_limit: 21_000,
                    to: Address::left_padding_from(&(0x100_0000 + i).to_be_bytes()),
                    value: U256::from(1_000u64),
                    input: Bytes::new(),
                    access_list: Default::default(),
                    alg_type: n42_tx_types::ALG_ED25519,
                    pubkey: Bytes::copy_from_slice(key.verifying_key().as_bytes()),
            }
            .sign_ed25519(&key);
            cache.insert(*tx.hash(), tx.tx().sender());
            let start = buffer.len();
            N42TxEnvelope::AltSig(tx).encode_2718(&mut buffer);
            bounds.push(start..buffer.len());
        }
        let buffer = Bytes::from(buffer);
        let shared: Vec<Bytes> = bounds.iter().map(|range| buffer.slice(range.clone())).collect();
        let apart: Vec<Bytes> = shared.iter().map(|tx| Bytes::copy_from_slice(tx)).collect();
        let config = N42EvmConfig::new(n42_dev_chainspec());
        for (name, transactions) in [("one buffer", shared), ("a buffer each", apart)] {
            let mut input = payload(Vec::new());
            input.payload.as_v1_mut().transactions = transactions;
            let mut times = Vec::new();
            for _ in 0..14 {
                let at = std::time::Instant::now();
                let (txs, senders) = config.recover_payload_transactions(&input).expect("recovered");
                times.push(at.elapsed().as_secs_f64() * 1e3);
                assert_eq!((txs.len() as u64, senders.len() as u64), (count, count));
                assert_eq!(senders[1], txs[1].as_alt_sig().expect("0x50").tx().sender());
            }
            times.drain(..2);
            times.sort_by(f64::total_cmp);
            println!(
                "PAYLOAD_RECOVERY {name}: txs={count} threads={} median_ms={:.1} min_ms={:.1} max_ms={:.1}",
                rayon::current_num_threads(),
                times[times.len() / 2],
                times[0],
                times[times.len() - 1],
            );
        }
        // The cache is direct-mapped: a few of a block's entries displace
        // each other and are verified again.
        println!(
            "PAYLOAD_RECOVERY senders: hit={} miss={}",
            SENDER_HIT.load(Ordering::Relaxed),
            SENDER_MISS.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn payload_recovery_shares_cache_with_ingress_and_config_clones() {
        let tx = TransactionSigned::new_unhashed(
            Transaction::Legacy(TxLegacy::default()),
            Signature::test_signature(),
        );
        let expected = tx.try_recover().unwrap();
        let cache = SenderRecoveryCache::new(4);
        let config =
            N42EvmConfig::new(n42_dev_chainspec()).with_sender_recovery_cache(cache.clone());
        assert_eq!(cache.get(tx.tx_hash()), None);
        let input = payload(vec![tx.clone()]);
        for config in [config.clone(), config] {
            let (raw, convert) = config.tx_iterator_for_payload(&input).unwrap().into_parts();
            for tx in raw {
                assert!(convert.convert(tx).is_ok());
            }
            assert_eq!(cache.get(tx.tx_hash()), Some(expected));
        }
    }

    /// Data-ahead (b) follower cost, timed (perf branch): a block of
    /// `N42_BENCH_TXS` (190,476) Ethereum transactions whose senders a full
    /// frame store (4,096 frames of 1,250) holds; on 24 threads: decode only,
    /// the per-transaction lookup (one shared lock each), the per-block lookup
    /// (`FrameStore::senders_of_all`), and the whole x8 payload path; each
    /// without and with a writer filing a frame every 7 ms.
    ///
    /// `cargo test --profile profiling -p n42-execution --lib frame_sender_lookup_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "timing run, not a check"]
    fn frame_sender_lookup_cost() {
        use alloy_consensus::transaction::TxHashRef;
        use alloy_eips::eip2718::Encodable2718;
        use rayon::prelude::*;
        // SAFETY: set before any thread of this test reads them; the test runs alone (ignored, by name).
        unsafe {
            std::env::set_var("N42_FRAME_REF_BLOCKS", "1");
        }
        const FRAME: usize = 1_250;
        let n: usize = std::env::var("N42_BENCH_TXS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(190_476);
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut word = || {
            let mut out = [0u8; 32];
            for chunk in out.chunks_mut(8) {
                chunk.copy_from_slice(&next().to_be_bytes());
            }
            out
        };
        let raw: Vec<Bytes> = (0..n as u64)
            .map(|i| {
                let tx = TransactionSigned::new_unhashed(
                    Transaction::Legacy(TxLegacy {
                        nonce: i,
                        gas_limit: 21_000,
                        gas_price: 1_000_000_000,
                        ..Default::default()
                    }),
                    Signature::new(U256::from(i + 1), U256::from(i + 7), i % 2 == 0),
                );
                Bytes::from(N42TxEnvelope::Eth(tx).encoded_2718())
            })
            .collect();
        let hashes: Vec<B256> = raw
            .par_iter()
            .map(|bytes| *N42TxEnvelope::decode_2718_exact(bytes).unwrap().tx_hash())
            .collect();
        let store = n42_tx_types::FrameStore::global();
        let block_frames = n.div_ceil(FRAME);
        let filler = 4_096usize.saturating_sub(block_frames);
        let dummy = Bytes::from_static(&[0]);
        for _ in 0..filler {
            let hs: Vec<B256> = (0..FRAME).map(|_| B256::from(word())).collect();
            let ss: Vec<alloy_primitives::Address> = hs
                .iter()
                .map(|h| alloy_primitives::Address::from_slice(&h[..20]))
                .collect();
            assert!(store.insert_with_senders(
                B256::from(word()),
                vec![dummy.clone(); FRAME],
                hs,
                ss
            ));
        }
        for (part_raw, part_hash) in raw.chunks(FRAME).zip(hashes.chunks(FRAME)) {
            let ss = part_hash
                .iter()
                .map(|h| alloy_primitives::Address::from_slice(&h[12..]))
                .collect();
            assert!(store.insert_with_senders(
                B256::from(word()),
                part_raw.to_vec(),
                part_hash.to_vec(),
                ss
            ));
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(24)
            .build()
            .unwrap();
        let median = |mut v: Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[v.len() / 2]
        };
        let time = |f: &(dyn Fn() + Sync)| {
            median(
                (0..7)
                    .map(|_| {
                        let started = std::time::Instant::now();
                        pool.install(f);
                        started.elapsed().as_secs_f64() * 1_000.0
                    })
                    .collect(),
            )
        };
        let run = |label: &str| {
            let decode = time(&|| {
                let _: Vec<_> = raw
                    .par_iter()
                    .map(|b| N42TxEnvelope::decode_2718_exact(b).unwrap())
                    .collect();
            });
            let decode_hash = time(&|| {
                let v: Vec<_> = raw
                    .par_iter()
                    .map(|b| {
                        let tx = N42TxEnvelope::decode_2718_exact(b).unwrap();
                        let _ = tx.tx_hash();
                        tx
                    })
                    .collect();
                drop(v);
            });
            let whole_kept = {
                let mut samples = Vec::new();
                for _ in 0..7 {
                    let started = std::time::Instant::now();
                    let out = pool.install(|| recover_payload_transactions_x8(None, &raw));
                    samples.push(started.elapsed().as_secs_f64() * 1_000.0);
                    drop(out);
                }
                median(samples)
            };
            eprintln!(
                "FRAME_SENDER_LOOKUP {label}: decode_and_hash_ms={decode_hash:.1} x8_path_without_drop_ms={whole_kept:.1}"
            );
            let per_tx = time(&|| {
                let found = hashes
                    .par_iter()
                    .filter(|h| store.sender_of(h).is_some())
                    .count();
                assert_eq!(found, n);
            });
            let per_block = time(&|| {
                let found = store
                    .senders_of_all(&hashes, 16)
                    .iter()
                    .filter(|s| s.is_some())
                    .count();
                assert_eq!(found, n);
            });
            let whole = time(&|| {
                let out = recover_payload_transactions_x8(None, &raw);
                assert!(
                    out.iter()
                        .all(|r| matches!(r, Ok((_, Some(SenderSource::EthFrame)))))
                );
            });
            eprintln!(
                "FRAME_SENDER_LOOKUP {label}: txs={n} store_frames={} decode_ms={decode:.1} \
                 per_tx_lookup_ms={per_tx:.1} per_block_lookup_ms={per_block:.1} x8_path_ms={whole:.1}",
                filler + block_frames
            );
        };
        run("no writer");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let stop = stop.clone();
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            std::thread::spawn(move || {
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let hs: Vec<B256> = (0..FRAME)
                        .map(|i| {
                            seed = seed
                                .wrapping_mul(6_364_136_223_846_793_005)
                                .wrapping_add(i as u64);
                            B256::from(U256::from(seed) << 64 | U256::from(n))
                        })
                        .collect();
                    let ss = hs
                        .iter()
                        .map(|h| alloy_primitives::Address::from_slice(&h[..20]))
                        .collect();
                    let root = B256::from(U256::from(seed ^ 0x5555) << 128 | U256::from(n));
                    store.insert_with_senders(root, vec![Bytes::from_static(&[0]); FRAME], hs, ss);
                    n += 1;
                    std::thread::sleep(std::time::Duration::from_millis(7));
                }
                n
            })
        };
        run("writer every 7 ms");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "FRAME_SENDER_LOOKUP writer filed {} frames",
            writer.join().unwrap()
        );
    }

    /// X1: the batched path gives every transaction the same sender, or the
    /// same failure, as the per-transaction path; with and without a cache.
    /// Random signatures (most recover, some do not), high-s, zero and
    /// out-of-range values.
    #[test]
    fn payload_recovery_x8_matches_per_transaction_recovery() {
        use alloy_eips::eip2718::Encodable2718;
        use alloy_consensus::transaction::TxHashRef;
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut word = || {
            let mut out = [0u8; 32];
            for chunk in out.chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                chunk.copy_from_slice(&state.to_be_bytes());
            }
            U256::from_be_bytes(out)
        };
        let half_n = U256::from_be_slice(&alloy_primitives::hex!(
            "7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a0"
        ));
        let mut raw = Vec::new();
        for i in 0..3_000u64 {
            let (r, s) = match i % 50 {
                0 => (U256::ZERO, U256::ZERO),
                1 => (U256::MAX, word()),
                2 => (word(), half_n + U256::from(1)),
                3 => (word(), half_n),
                _ => (word(), word() >> 1),
            };
            let tx = TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy { nonce: i, gas_limit: 21_000, ..Default::default() }),
                Signature::new(r, s, i % 3 == 0),
            );
            raw.push(Bytes::from(N42TxEnvelope::Eth(tx).encoded_2718()));
        }
        let cache = SenderRecoveryCache::new(8_192);
        for cache in [None, Some(&cache), Some(&cache)] {
            let batched = recover_payload_transactions_x8(cache, &raw);
            let (mut ok, mut failed) = (0, 0);
            for (tx, batched) in raw.iter().zip(batched) {
                let single = recover_payload_transaction(None, tx);
                match (single, batched) {
                    (Ok((a, _)), Ok((b, _))) => {
                        assert_eq!(a.signer(), b.signer());
                        assert_eq!(TxHashRef::tx_hash(a.inner()), TxHashRef::tx_hash(b.inner()));
                        ok += 1;
                    }
                    (Err(_), Err(_)) => failed += 1,
                    (single, batched) => {
                        panic!("differ: single ok {} batched ok {}", single.is_ok(), batched.is_ok())
                    }
                }
            }
            assert!(ok > 1_000 && failed > 60, "ok {ok} failed {failed}");
        }
    }

    /// The parallel split gives the serial one's result, counts and first failure.
    #[test]
    fn recovered_payload_splits_the_same_in_parallel() {
        use alloy_consensus::transaction::TxHashRef;
        let make = |failed: &[usize]| -> Vec<RecoveredPayloadTx> {
            (0..5_000usize)
                .map(|i| {
                    if failed.contains(&i) {
                        return Err(AnyError::new(std::io::Error::other(format!("failed {i}"))));
                    }
                    let tx = N42TxEnvelope::Eth(TransactionSigned::new_unhashed(
                        Transaction::Legacy(TxLegacy { nonce: i as u64, ..Default::default() }),
                        Signature::new(U256::from(1), U256::from(1), false),
                    ));
                    let source = match i % 4 {
                        0 => None,
                        1 => Some(SenderSource::EthHit),
                        2 => Some(SenderSource::EthMiss),
                        _ => Some(SenderSource::EthFrame),
                    };
                    let sender = alloy_primitives::Address::left_padding_from(&i.to_be_bytes());
                    Ok((tx.with_signer(sender), source))
                })
                .collect()
        };
        for len in [0, 1, 5_000] {
            let cut = |mut v: Vec<RecoveredPayloadTx>| {
                v.truncate(len);
                v
            };
            let one = split_recovered(cut(make(&[]))).unwrap();
            let many = split_recovered_parallel(cut(make(&[]))).unwrap();
            assert_eq!((one.0.len(), one.2), (len, many.2));
            assert_eq!(one.1, many.1);
            assert!(one.0.iter().map(TxHashRef::tx_hash).eq(many.0.iter().map(TxHashRef::tx_hash)));
        }
        for split in [split_recovered, split_recovered_parallel] {
            let error = split(make(&[4_321, 77, 78])).unwrap_err();
            assert_eq!(error.to_string(), "failed 77");
        }
    }

    /// A follower's recovery of a full block whose senders a large frame store
    /// holds, by stage. Signatures are arbitrary: no sender is recovered here.
    ///
    /// `RAYON_NUM_THREADS=8 N42_SECP_X8=1 N42_FRAME_REF_BLOCKS=1 N42_FRAME_STORE_FRAMES=4096 cargo test
    /// --release -p n42-execution --lib payload_recovery_from_held_frames -- --ignored --nocapture`
    #[test]
    #[ignore = "timing run, not a check"]
    fn payload_recovery_from_held_frames_by_stage() {
        use alloy_consensus::transaction::TxHashRef;
        use alloy_eips::eip2718::Encodable2718;
        use rayon::prelude::*;
        use std::time::Instant;
        const FRAME: usize = 625;
        const FRAMES: usize = 4_096;
        const BLOCK: usize = 190_000;
        assert!(n42_tx_types::frame_ref_blocks_enabled());
        let store = n42_tx_types::FrameStore::global();
        let raw_of = |index: usize| {
            let tx = TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy {
                    nonce: index as u64,
                    gas_limit: 60_000,
                    input: vec![index as u8; 68].into(),
                    ..Default::default()
                }),
                Signature::new(U256::from(index + 1), U256::from(index + 7), false),
            );
            Bytes::from(N42TxEnvelope::Eth(tx).encoded_2718())
        };
        for frame in 0..FRAMES {
            let raw: Vec<Bytes> =
                (0..FRAME).into_par_iter().map(|i| raw_of(frame * FRAME + i)).collect();
            let hashes: Vec<B256> = raw.iter().map(alloy_primitives::keccak256).collect();
            let senders =
                hashes.iter().map(|h| alloy_primitives::Address::from_slice(&h[12..])).collect();
            store.insert_with_senders(n42_tx_types::frame_root(&hashes), raw, hashes, senders);
        }
        let config = N42EvmConfig::new(n42_dev_chainspec());
        for round in 0..4 {
            // As after an expanded reference body: slices of one buffer.
            let first = round * BLOCK;
            let mut buffer = Vec::new();
            let mut ends = Vec::with_capacity(BLOCK);
            for index in first..first + BLOCK {
                buffer.extend_from_slice(&raw_of(index));
                ends.push(buffer.len());
            }
            let buffer = Bytes::from(buffer);
            let mut start = 0;
            let raw: Vec<Bytes> = ends
                .into_iter()
                .map(|end| buffer.slice(std::mem::replace(&mut start, end)..end))
                .collect();

            let at = Instant::now();
            let decoded: Vec<N42TxEnvelope> =
                raw.par_iter().map(|b| N42TxEnvelope::decode_2718_exact(b).unwrap()).collect();
            let decode = at.elapsed();
            let at = Instant::now();
            let hashes: Vec<B256> = decoded.par_iter().map(|tx| *tx.tx_hash()).collect();
            let hash = at.elapsed();
            let at = Instant::now();
            let held = store.senders_of_all(&hashes, rayon::current_num_threads());
            let lookup = at.elapsed();
            assert!(held.iter().all(Option::is_some));
            let at = Instant::now();
            let whole = recover_payload_transactions_x8(None, &raw);
            let batched = at.elapsed();
            drop(whole);
            let mut data = payload(Vec::new());
            data.payload.as_v1_mut().transactions = raw.clone();
            let at = Instant::now();
            let all = config.recover_payload_transactions(&data).unwrap();
            let full = at.elapsed();
            assert_eq!(all.1.len(), BLOCK);
            drop(all);
            let whole = recover_payload_transactions_x8(None, &raw);
            let at = Instant::now();
            let split = split_recovered(whole).unwrap();
            let serial = at.elapsed();
            drop(split);
            let whole = recover_payload_transactions_x8(None, &raw);
            let at = Instant::now();
            let split = split_recovered_parallel(whole).unwrap();
            let parallel = at.elapsed();
            drop(split);
            println!(
                "round {round}: decode {decode:?} hash {hash:?} lookup {lookup:?} | batched {batched:?} | whole call {full:?} | split serial {serial:?} parallel {parallel:?}"
            );
        }
    }

    #[test]
    fn payload_recovery_rejects_invalid_signatures_with_or_without_cache() {
        let tx = TransactionSigned::new_unhashed(
            Transaction::Legacy(TxLegacy::default()),
            Signature::new(U256::ZERO, U256::ZERO, false),
        );
        let cache = SenderRecoveryCache::new(4);
        let config = N42EvmConfig::new(n42_dev_chainspec());
        let input = payload(vec![tx.clone()]);
        for config in [
            config.clone(),
            config.with_sender_recovery_cache(cache.clone()),
        ] {
            let (raw, convert) = config.tx_iterator_for_payload(&input).unwrap().into_parts();
            for tx in raw {
                assert!(convert.convert(tx).is_err());
            }
            assert_eq!(cache.get(tx.tx_hash()), None);
        }
    }

    #[test]
    fn test_evm_config_creation() {
        let chain_spec = n42_dev_chainspec();
        let config = N42EvmConfig::new(chain_spec);

        // Should not panic, and the config should be usable.
        assert_eq!(
            config.chain_spec().chain().id(),
            N42_CHAIN_ID,
            "chain_spec should have N42 chain ID"
        );
    }

    #[test]
    fn test_evm_config_chain_spec() {
        let chain_spec = n42_dev_chainspec();
        let config = N42EvmConfig::new(chain_spec.clone());
        assert!(Arc::ptr_eq(config.chain_spec(), &chain_spec));
    }

    #[test]
    fn test_evm_config_inner() {
        let chain_spec = n42_dev_chainspec();
        let config = N42EvmConfig::new(chain_spec);
        let _inner = config.inner();
    }

    #[test]
    fn test_evm_config_clone() {
        let chain_spec = n42_dev_chainspec();
        let config = N42EvmConfig::new(chain_spec);
        let cloned = config.clone();

        assert_eq!(
            cloned.chain_spec().chain().id(),
            config.chain_spec().chain().id(),
            "cloned config should have the same chain ID"
        );
    }

    #[test]
    fn test_evm_config_debug() {
        let chain_spec = n42_dev_chainspec();
        let config = N42EvmConfig::new(chain_spec);
        let debug_str = format!("{:?}", config);
        assert!(!debug_str.is_empty());
    }
}
