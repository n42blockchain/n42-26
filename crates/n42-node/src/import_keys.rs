//! The restored-slot registry keys of blocks the parallel import executed,
//! kept for their root jobs (perf, `N42_ROOT_KEY`, default off).
//!
//! The root job looks up what the block's execution recorded by a key over
//! the block's transaction hashes. The engine's copy of the block has not
//! hashed its transactions yet, so making the key costs one Keccak-256 a
//! transaction on one thread, about 74 ms of a full block. The executor
//! that produced the block's filed output has already made the same key.
//!
//! - `N42_ROOT_KEY=reuse`: the job takes that key, filed under the block's
//!   hash beside the output and dropped with it. Without one it falls back
//!   to `parallel`.
//! - `N42_ROOT_KEY=parallel`: the hashes are made on the worker pool first;
//!   whoever reads them later finds them made.
//!
//! The key is only a name in this process's registry. A wrong one gives other
//! operations and so another root, which the job compares with the header's.

use alloy_consensus::transaction::TxHashRef as _;
use alloy_primitives::B256;
use n42_tx_types::Block;
use reth_primitives_traits::SealedBlock;
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock, PoisonError},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Serial,
    Parallel,
    Reuse,
}

fn mode_of(value: Option<&str>) -> Mode {
    match value {
        Some("reuse") => Mode::Reuse,
        Some("parallel") => Mode::Parallel,
        _ => Mode::Serial,
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("N42_ROOT_KEY").ok().as_deref()))
}

/// Blocks whose keys are kept; an import's is dropped once it is answered.
const KEPT: usize = 8;

static KEYS: Mutex<VecDeque<(B256, B256)>> = Mutex::new(VecDeque::new());

fn with_keys<T>(f: impl FnOnce(&mut VecDeque<(B256, B256)>) -> T) -> T {
    f(&mut KEYS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Files the key block `hash`'s execution was recorded under.
pub(crate) fn file(hash: B256, key: B256) {
    with_keys(|keys| {
        keys.retain(|(held, _)| *held != hash);
        keys.push_back((hash, key));
        while keys.len() > KEPT {
            keys.pop_front();
        }
    });
}

/// Drops the key filed for block `hash`.
pub(crate) fn forget(hash: &B256) {
    with_keys(|keys| keys.retain(|(held, _)| held != hash));
}

fn filed(hash: &B256) -> Option<B256> {
    with_keys(|keys| {
        keys.iter()
            .find(|(held, _)| held == hash)
            .map(|(_, key)| *key)
    })
}

/// The key of `block`'s execution under the environment `env_key` names.
pub(crate) fn key_for(block: &SealedBlock<Block>, env_key: B256) -> B256 {
    key_as(mode(), block, env_key)
}

fn key_as(mode: Mode, block: &SealedBlock<Block>, env_key: B256) -> B256 {
    if mode == Mode::Reuse
        && let Some(key) = filed(&block.hash())
    {
        metrics::counter!("n42_root_key_total", "source" => "import").increment(1);
        return key;
    }
    if mode != Mode::Serial {
        use rayon::prelude::*;
        block.body().transactions.par_iter().for_each(|tx| {
            tx.tx_hash();
        });
        metrics::counter!("n42_root_key_total", "source" => "parallel").increment(1);
    }
    crate::qmdb_state::gov5_restored_slots_key(block, env_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, TxLegacy};
    use alloy_primitives::Signature;
    use n42_tx_types::N42TxEnvelope;
    use reth_ethereum_primitives::{Transaction, TransactionSigned};

    fn block(first: u64) -> SealedBlock<Block> {
        let transactions = (first..first + 50)
            .map(|nonce| {
                let tx = Transaction::Legacy(TxLegacy {
                    nonce,
                    ..Default::default()
                });
                N42TxEnvelope::Eth(TransactionSigned::new_unhashed(
                    tx,
                    Signature::test_signature(),
                ))
            })
            .collect();
        let body = alloy_consensus::BlockBody {
            transactions,
            ..Default::default()
        };
        SealedBlock::seal_slow(Block {
            header: Header {
                number: first,
                ..Default::default()
            },
            body,
        })
    }

    #[test]
    fn the_modes_give_the_serial_key_and_a_filed_one_is_used_only_when_asked() {
        let env = B256::repeat_byte(7);
        let serial = key_as(Mode::Serial, &block(1), env);
        assert_eq!(
            serial,
            crate::qmdb_state::gov5_restored_slots_key(&block(1), env)
        );
        assert_eq!(key_as(Mode::Parallel, &block(1), env), serial);
        assert_eq!(key_as(Mode::Reuse, &block(1), env), serial, "nothing filed");
        let marker = B256::repeat_byte(0xaa);
        file(block(1).hash(), marker);
        assert_eq!(key_as(Mode::Reuse, &block(1), env), marker);
        assert_ne!(
            key_as(Mode::Reuse, &block(100), env),
            marker,
            "another block's"
        );
        assert_eq!(key_as(Mode::Serial, &block(1), env), serial);
        assert_eq!(key_as(Mode::Parallel, &block(1), env), serial);
        forget(&block(1).hash());
        assert_eq!(
            key_as(Mode::Reuse, &block(1), env),
            serial,
            "dropped with the output"
        );
    }

    #[test]
    fn unknown_values_leave_the_key_serial() {
        assert_eq!(mode_of(None), Mode::Serial);
        assert_eq!(mode_of(Some("1")), Mode::Serial);
        assert_eq!(mode_of(Some("reuse")), Mode::Reuse);
        assert_eq!(mode_of(Some("parallel")), Mode::Parallel);
    }
}
