//! The engine's conversion of a payload into its block without upstream's
//! serial passes over the transactions (perf, `N42_PAYLOAD_CONVERT`, default
//! off).
//!
//! Upstream decodes in parallel, but gathers the results on one thread, and
//! every worker releases its raw transactions on the one reference count a
//! block received from the network shares between them.
//!
//! - `N42_PAYLOAD_CONVERT=parallel`: each transaction is decoded into its
//!   place of the result, from borrowed bytes. A transactions root that is
//!   not known yet is made beside the decoding.
//! - `N42_PAYLOAD_CONVERT=reuse`: also takes the transactions the parallel
//!   import decoded from the same bytes. Without them it falls back to
//!   `parallel`.
//!
//! The checks are upstream's (`ensure_well_formed_payload`), in its order.
//! The block hash is compared by the caller, over the native header.

use alloy_eips::{Decodable2718, Typed2718};
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_engine::{ExecutionData, PayloadError};
use n42_tx_types::{Block, BlockBody, N42TxEnvelope};
use rayon::prelude::*;
use reth_chainspec::EthereumHardforks;
use reth_payload_validator::{amsterdam, cancun, prague, shanghai};
use reth_primitives_traits::{Block as _, SealedBlock};
use std::{
    collections::VecDeque,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Upstream,
    Parallel,
    Reuse,
}

fn mode_of(value: Option<&str>) -> Mode {
    match value {
        Some("reuse") => Mode::Reuse,
        Some("parallel") => Mode::Parallel,
        _ => Mode::Upstream,
    }
}

pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("N42_PAYLOAD_CONVERT").ok().as_deref()))
}

/// Below this many transactions one thread does the work.
const PARALLEL_FROM: usize = 1_024;

/// Imported blocks whose transactions are kept; an import's are dropped once
/// it is answered.
const KEPT: usize = 2;

/// Transactions and the bytes they were decoded from.
struct Decoded {
    raw: Vec<Bytes>,
    transactions: Vec<N42TxEnvelope>,
}

static FILED: Mutex<VecDeque<(B256, Decoded)>> = Mutex::new(VecDeque::new());

fn with_filed<T>(f: impl FnOnce(&mut VecDeque<(B256, Decoded)>) -> T) -> T {
    f(&mut FILED.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Frees `value` on the worker pool.
fn retire<T: Send + 'static>(value: T) {
    rayon::spawn(move || drop(value));
}

/// Files the transactions block `hash`'s import decoded from `raw`.
pub(crate) fn file(hash: B256, raw: Vec<Bytes>, transactions: Vec<N42TxEnvelope>) {
    let dropped = with_filed(|filed| {
        let mut dropped = Vec::new();
        if let Some(at) = filed.iter().position(|(held, _)| *held == hash) {
            dropped.extend(filed.remove(at));
        }
        filed.push_back((hash, Decoded { raw, transactions }));
        while filed.len() > KEPT {
            dropped.extend(filed.pop_front());
        }
        dropped
    });
    if !dropped.is_empty() {
        retire(dropped);
    }
}

fn take(hash: &B256) -> Option<Decoded> {
    with_filed(|filed| {
        let at = filed.iter().position(|(held, _)| held == hash)?;
        filed.remove(at).map(|(_, decoded)| decoded)
    })
}

/// Drops what was filed for block `hash`.
pub(crate) fn forget(hash: &B256) {
    if let Some(decoded) = take(hash) {
        retire(decoded);
    }
}

fn same_bytes(a: &Bytes, b: &Bytes) -> bool {
    a.len() == b.len() && (a.as_ptr() == b.as_ptr() || a == b)
}

/// The transactions filed for `hash`, if they were decoded from exactly `raw`.
fn take_decoded_from(hash: &B256, raw: &[Bytes]) -> Option<Vec<N42TxEnvelope>> {
    let filed = take(hash)?;
    let same = filed.raw.len() == raw.len()
        && filed.transactions.len() == raw.len()
        && filed
            .raw
            .par_iter()
            .with_min_len(PARALLEL_FROM)
            .zip(raw)
            .all(|(filed, raw)| same_bytes(filed, raw));
    if !same {
        retire(filed);
        return None;
    }
    retire(filed.raw);
    Some(filed.transactions)
}

fn decode(raw: &Bytes) -> Result<N42TxEnvelope, PayloadError> {
    N42TxEnvelope::decode_2718_exact(raw)
        .map_err(alloy_rlp::Error::from)
        .map_err(PayloadError::from)
}

/// Decodes `raw`; the first failure in block order is the one returned.
pub(crate) fn decode_all(raw: &[Bytes]) -> Result<Vec<N42TxEnvelope>, PayloadError> {
    if raw.len() < PARALLEL_FROM {
        return raw.iter().map(decode).collect();
    }
    // Collecting `Result`s would gather the workers' parts on one thread. A
    // failure leaves a placeholder and its index; the list is then dropped.
    let failed = AtomicUsize::new(usize::MAX);
    let transactions: Vec<_> = raw
        .par_iter()
        .enumerate()
        .map(|(index, raw)| {
            decode(raw).unwrap_or_else(|_| {
                failed.fetch_min(index, Ordering::Relaxed);
                placeholder()
            })
        })
        .collect();
    match failed.into_inner() {
        usize::MAX => Ok(transactions),
        index => {
            retire(transactions);
            Err(decode(&raw[index]).expect_err("decoding is deterministic"))
        }
    }
}

fn placeholder() -> N42TxEnvelope {
    N42TxEnvelope::Eth(reth_ethereum_primitives::TransactionSigned::new_unhashed(
        reth_ethereum_primitives::Transaction::Legacy(Default::default()),
        alloy_primitives::Signature::new(Default::default(), Default::default(), false),
    ))
}

/// Whether a fork rule reads this transaction: the blob (0x03) and the
/// set-code (0x04) type.
fn fork_checked(tx: &N42TxEnvelope) -> bool {
    matches!(tx.ty(), 0x03 | 0x04)
}

/// The block `payload` describes, with the fork rules checked, as
/// `ensure_well_formed_payload` returns it for a payload that names its
/// standard header's hash. `hash` is the hash the block is known by, under
/// which an import files its transactions; `root` its transactions root if
/// this node already derived it from these transactions.
pub(crate) fn standard_block(
    chain_spec: &impl EthereumHardforks,
    payload: ExecutionData,
    hash: &B256,
    root: Option<B256>,
    mode: Mode,
) -> Result<Block, PayloadError> {
    let ExecutionData {
        mut payload,
        sidecar,
    } = payload;
    let raw = std::mem::take(payload.transactions_mut());
    let filed = (mode == Mode::Reuse)
        .then(|| take_decoded_from(hash, &raw))
        .flatten();
    metrics::counter!("n42_payload_convert_total", "source" => if filed.is_some() { "import" } else { "decoded" })
        .increment(1);
    let derive_root =
        || root.unwrap_or_else(|| alloy_consensus::proofs::ordered_trie_root_encoded(&raw));
    let (root, transactions) = match filed {
        Some(transactions) => (derive_root(), Ok(transactions)),
        None if root.is_some() || raw.len() < PARALLEL_FROM => (derive_root(), decode_all(&raw)),
        None => {
            let mut decoded = None;
            let root = rayon::in_place_scope(|scope| {
                scope.spawn(|_| decoded = Some(decode_all(&raw)));
                derive_root()
            });
            (root, decoded.expect("the scope waits for it"))
        }
    };
    if raw.len() >= PARALLEL_FROM {
        retire(raw);
    }
    // What the header's fields fail with comes before a decoding failure.
    let alloy_consensus::Block { header, body } =
        payload.into_block_with_sidecar_raw_with_transactions_root(&sidecar, root)?;
    let transactions = transactions?;
    let timestamp = header.timestamp;
    // The fork rules look for blob and set-code transactions, one thread over
    // the whole list. A list without either passes them as an empty one does.
    let whole = transactions
        .par_iter()
        .with_min_len(PARALLEL_FROM)
        .any(fork_checked);
    let (checked, attach) = if whole {
        (transactions, None)
    } else {
        (Vec::new(), Some(transactions))
    };
    let sealed: SealedBlock<Block> = Block {
        header,
        body: BlockBody {
            transactions: checked,
            ommers: Vec::new(),
            withdrawals: body.withdrawals,
        },
    }
    .seal_slow();
    shanghai::ensure_well_formed_fields(
        sealed.body(),
        chain_spec.is_shanghai_active_at_timestamp(timestamp),
    )?;
    cancun::ensure_well_formed_fields(
        &sealed,
        sidecar.cancun(),
        chain_spec.is_cancun_active_at_timestamp(timestamp),
    )?;
    prague::ensure_well_formed_fields(
        sealed.body(),
        sidecar.prague(),
        chain_spec.is_prague_active_at_timestamp(timestamp),
    )?;
    amsterdam::ensure_well_formed_fields(
        &sealed,
        chain_spec.is_amsterdam_active_at_timestamp(timestamp),
    )?;
    let mut block = sealed.into_block();
    if let Some(transactions) = attach {
        block.body.transactions = transactions;
    }
    Ok(block)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine_validator::N42EngineValidator;
    use alloy_consensus::{
        Header, SignableTransaction, TxEip1559, TxEip4844, TxEip7702, TxLegacy, TxType,
        proofs::calculate_transaction_root,
    };
    use alloy_eips::{Encodable2718, eip4895::Withdrawals};
    use alloy_primitives::{Address, Signature, TxKind, U256};
    use n42_consensus::{Gov5NativeHeader, N42HeaderProfile, gov5_native_rewards_root};
    use reth_chainspec::{Chain, ChainSpec, ChainSpecBuilder};
    use reth_ethereum_primitives::TransactionSigned;
    use std::sync::Arc;

    /// A transfer of type `ty`; decoding does not recover its signer.
    pub(crate) fn transfer(ty: TxType, n: u64) -> N42TxEnvelope {
        let mut to = [0xa2_u8; 20];
        to[12..].copy_from_slice(&n.to_be_bytes());
        let to = Address::from(to);
        let word = |salt: u8| {
            let mut preimage = n.to_be_bytes().to_vec();
            preimage.push(salt);
            U256::from_be_bytes(alloy_primitives::keccak256(preimage).0)
        };
        let signature = Signature::new(word(1), word(2), n.is_multiple_of(2));
        let (nonce, chain_id, value) = (n % 64, 94, U256::from(1_000_000 + n));
        let tx: TransactionSigned = match ty {
            TxType::Legacy => TxLegacy {
                chain_id: Some(chain_id),
                nonce,
                gas_price: 1_000_000_000,
                gas_limit: 21_000,
                to: TxKind::Call(to),
                value,
                ..Default::default()
            }
            .into_signed(signature)
            .into(),
            TxType::Eip4844 => TxEip4844 {
                chain_id,
                nonce,
                to,
                value,
                blob_versioned_hashes: vec![B256::repeat_byte(1), B256::with_last_byte(n as u8)],
                ..Default::default()
            }
            .into_signed(signature)
            .into(),
            TxType::Eip7702 => TxEip7702 {
                chain_id,
                nonce,
                to,
                value,
                ..Default::default()
            }
            .into_signed(signature)
            .into(),
            _ => TxEip1559 {
                chain_id,
                nonce,
                max_fee_per_gas: 1_000_000_000,
                gas_limit: 21_000,
                to: TxKind::Call(to),
                value,
                ..Default::default()
            }
            .into_signed(signature)
            .into(),
        };
        tx.into()
    }

    pub(crate) fn validator(chain_spec: ChainSpec) -> N42EngineValidator<ChainSpec> {
        N42EngineValidator::new(Arc::new(chain_spec), N42HeaderProfile::Gov5H2)
    }

    fn builder() -> ChainSpecBuilder {
        ChainSpecBuilder::default()
            .chain(Chain::from_id(94))
            .genesis(Default::default())
    }

    pub(crate) fn cancun() -> ChainSpec {
        builder().cancun_activated().build()
    }

    /// A payload under the live gov5 H2 header, whose encoding the network
    /// layer remembered, over a parent that has the same gas limit and half
    /// of it used.
    pub(crate) fn native_payload(
        transactions: Vec<N42TxEnvelope>,
        parent: &Header,
    ) -> ExecutionData {
        let header = Header {
            parent_hash: parent.hash_slow(),
            number: parent.number + 1,
            timestamp: parent.timestamp + 1,
            gas_limit: parent.gas_limit,
            gas_used: 21_000 * transactions.len() as u64,
            ommers_hash: B256::ZERO,
            transactions_root: calculate_transaction_root(&transactions),
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(gov5_native_rewards_root(&[])),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::repeat_byte(0x22)),
            extra_data: [b"N42H".as_slice(), &[0_u8; 104]].concat().into(),
            ..Default::default()
        };
        let native = Gov5NativeHeader {
            header: header.clone(),
            mobile_registry_root: Some(B256::ZERO),
        };
        let hash = n42_consensus::remember_gov5_native_header(&native.encode());
        let block = Block {
            header,
            body: BlockBody {
                transactions,
                withdrawals: Some(Withdrawals::default()),
                ..Default::default()
            },
        };
        ExecutionData::from_block_unchecked(hash, &block)
    }

    pub(crate) fn parent() -> Header {
        Header {
            number: 13_560_375,
            timestamp: 1_746_000_000,
            gas_limit: 8_000_000_000,
            gas_used: 4_000_000_000,
            ommers_hash: B256::ZERO,
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(gov5_native_rewards_root(&[])),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            extra_data: [b"N42H".as_slice(), &[0_u8; 104]].concat().into(),
            ..Default::default()
        }
    }

    /// Tests that file transactions run one at a time: few blocks are kept.
    fn filed_guard() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn transfers(count: u64) -> Vec<N42TxEnvelope> {
        (0..count)
            .map(|n| {
                let ty = if n.is_multiple_of(2) {
                    TxType::Legacy
                } else {
                    TxType::Eip1559
                };
                transfer(ty, n)
            })
            .collect()
    }

    /// Converts `payload` upstream's way and in both modes here, with and
    /// without what an import would have filed, and requires one result: the
    /// same block, or the same refusal, which is returned.
    #[track_caller]
    fn agree(chain_spec: &ChainSpec, payload: &ExecutionData) -> Result<(), String> {
        let _filed = filed_guard();
        let validator = validator(chain_spec.clone());
        let run = |mode| {
            validator
                .convert_with(payload.clone(), mode)
                .map(|block| {
                    assert_eq!(block.hash(), payload.block_hash());
                    block.into_block()
                })
                .map_err(|error| format!("{error:?}"))
        };
        let hash = payload.block_hash();
        let raw = payload.payload.transactions();
        let upstream = run(Mode::Upstream);
        assert_eq!(run(Mode::Parallel), upstream);
        forget(&hash);
        assert_eq!(run(Mode::Reuse), upstream, "nothing filed");
        if let Ok(transactions) = decode_all(raw) {
            file(hash, raw.clone(), transactions);
            assert_eq!(run(Mode::Reuse), upstream, "the import's transactions");
            // A payload refused before its transactions are looked at takes nothing.
            forget(&hash);
        }
        upstream.map(drop)
    }

    #[test]
    fn valid_payloads_give_upstreams_block() {
        for count in [0, 1, 3, PARALLEL_FROM as u64 - 1, 3_000] {
            agree(&cancun(), &native_payload(transfers(count), &parent())).unwrap();
        }
        // Blob and set-code transactions where their forks allow them.
        for at in [0, 1_500, 2_999] {
            let mut transactions = transfers(3_000);
            transactions[at] = transfer(TxType::Eip4844, 5);
            agree(&cancun(), &native_payload(transactions, &parent())).unwrap();
            let mut transactions = transfers(3_000);
            transactions[at] = transfer(TxType::Eip7702, 5);
            let prague = builder().prague_activated().build();
            agree(&prague, &native_payload(transactions, &parent())).unwrap();
        }
    }

    #[test]
    fn malformed_transactions_are_refused_alike() {
        for count in [3, 3_000_usize] {
            let good = native_payload(transfers(count as u64), &parent());
            let mut trailing = good.payload.transactions()[0].to_vec();
            trailing.push(0);
            for bad in [
                vec![],
                vec![0x80],
                vec![0x7f, 0xc0],
                vec![0x02, 0xc0],
                trailing,
            ] {
                for at in [0, count / 2, count - 1] {
                    let mut payload = good.clone();
                    payload.payload.transactions_mut()[at] = bad.clone().into();
                    agree(&cancun(), &payload).unwrap_err();
                }
            }
        }
    }

    #[test]
    fn the_first_malformed_transaction_in_block_order_is_reported() {
        let mut raw: Vec<Bytes> = transfers(3_000)
            .iter()
            .map(|tx| tx.encoded_2718().into())
            .collect();
        raw[700] = Bytes::from_static(&[0x7f, 0xc0]);
        raw[2_900] = Bytes::new();
        let expected = format!("{:?}", decode(&raw[700]).unwrap_err());
        assert_ne!(expected, format!("{:?}", decode(&raw[2_900]).unwrap_err()));
        assert_eq!(format!("{:?}", decode_all(&raw).unwrap_err()), expected);
    }

    #[test]
    fn a_changed_payload_is_refused_alike() {
        let good = native_payload(transfers(3_000), &parent());
        let refused = |change: &dyn Fn(&mut ExecutionData)| {
            let mut payload = good.clone();
            change(&mut payload);
            agree(&cancun(), &payload).unwrap_err()
        };
        refused(&|p| p.payload.transactions_mut().swap(1, 2));
        refused(&|p| drop(p.payload.transactions_mut().pop()));
        refused(&|p| p.payload.set_block_hash(B256::repeat_byte(0x42)));
        refused(&|p| p.payload.as_v1_mut().gas_used += 1);
        refused(&|p| p.payload.as_v1_mut().state_root = B256::repeat_byte(3));
        refused(&|p| p.payload.set_extra_data(Bytes::from_static(b"not-n42h")));
        // A header field fails before a transaction does.
        let error = refused(&|p| {
            p.payload.as_v1_mut().base_fee_per_gas = U256::MAX;
            p.payload.transactions_mut()[0] = Bytes::new();
        });
        assert!(error.contains("BaseFee"), "{error}");
    }

    #[test]
    fn fork_rules_refuse_alike() {
        let (parent, count) = (parent(), 3_000);
        let shanghai = builder().shanghai_activated().build();
        let paris = builder().paris_activated().build();
        let prague = builder().prague_activated().build();
        let amsterdam = builder().amsterdam_activated().build();
        let good = native_payload(transfers(count), &parent);
        for (spec, expected) in [
            (&paris, "PreShanghaiBlockWithWithdrawals"),
            (&shanghai, "PreCancunBlockWithBlobGasUsed"),
            (&amsterdam, "PostAmsterdamBlockWithoutBlockAccessList"),
        ] {
            let error = agree(spec, &good).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        // A fork's transaction type before the fork, wherever it stands.
        for at in [0, 1_500, 2_999] {
            let mut transactions = transfers(count);
            transactions[at] = transfer(TxType::Eip7702, 5);
            let payload = native_payload(transactions, &parent);
            agree(&prague, &payload).unwrap();
            let error = agree(&cancun(), &payload).unwrap_err();
            assert!(
                error.contains("PrePragueBlockWithEip7702Transactions"),
                "{error}"
            );
        }
        // A V2 payload: no blob fields, so its blob transaction is what fails.
        let mut transactions = transfers(count);
        transactions[1_500] = transfer(TxType::Eip4844, 5);
        let blobs = native_payload(transactions, &parent);
        let v2 = |payload: &ExecutionData| match &payload.payload {
            alloy_rpc_types_engine::ExecutionPayload::V3(v3) => ExecutionData::new(
                alloy_rpc_types_engine::ExecutionPayload::V2(v3.payload_inner.clone()),
                alloy_rpc_types_engine::ExecutionPayloadSidecar::none(),
            ),
            _ => panic!("a Cancun header makes a V3 payload"),
        };
        let error = agree(&shanghai, &v2(&blobs)).unwrap_err();
        assert!(
            error.contains("PreCancunBlockWithBlobTransactions"),
            "{error}"
        );
        let error = agree(&cancun(), &v2(&good)).unwrap_err();
        assert!(
            error.contains("PostCancunBlockWithoutBlobGasUsed"),
            "{error}"
        );
        // Versioned hashes that are not the transactions', with and without
        // a blob transaction in the block.
        for payload in [&good, &blobs] {
            for hashes in [vec![], vec![B256::ZERO], vec![B256::ZERO; 2]] {
                if hashes.is_empty()
                    && payload.payload.transactions() == good.payload.transactions()
                {
                    continue;
                }
                let mut payload = payload.clone();
                payload.sidecar = alloy_rpc_types_engine::ExecutionPayloadSidecar::v3(
                    alloy_rpc_types_engine::CancunPayloadFields::new(
                        B256::repeat_byte(0x22),
                        hashes,
                    ),
                );
                let error = agree(&cancun(), &payload).unwrap_err();
                assert!(error.contains("InvalidVersionedHashes"), "{error}");
            }
        }
    }

    #[test]
    fn filed_transactions_serve_only_the_bytes_they_were_decoded_from() {
        let _filed = filed_guard();
        let payload = native_payload(transfers(2_000), &parent());
        let raw = payload.payload.transactions();
        let hash = B256::repeat_byte(0xc1);
        let file_all = || file(hash, raw.clone(), decode_all(raw).unwrap());
        // Equal bytes in another buffer are the same bytes.
        file_all();
        let copy: Vec<Bytes> = raw.iter().map(|tx| tx.to_vec().into()).collect();
        assert_eq!(
            take_decoded_from(&hash, &copy),
            Some(decode_all(raw).unwrap())
        );
        assert_eq!(take_decoded_from(&hash, raw), None, "taken");
        for change in 0..3 {
            file_all();
            let mut other = raw.clone();
            match change {
                0 => other.swap(700, 701),
                1 => drop(other.pop()),
                _ => other[1_999] = Bytes::from_static(&[0x80]),
            }
            assert_eq!(take_decoded_from(&hash, &other), None);
        }
        file_all();
        forget(&hash);
        assert_eq!(take_decoded_from(&hash, raw), None, "forgotten");
    }

    #[test]
    fn unknown_values_leave_the_conversion_to_upstream() {
        assert_eq!(mode_of(None), Mode::Upstream);
        assert_eq!(mode_of(Some("1")), Mode::Upstream);
        assert_eq!(mode_of(Some("parallel")), Mode::Parallel);
        assert_eq!(mode_of(Some("reuse")), Mode::Reuse);
    }
}
