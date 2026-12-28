//! Genesis switches for the native transaction path.
//!
//! Both are read from the genesis `config` object under the same keys n42-rs
//! uses (n42-rs `crates/chainspec/src/qmdb.rs` at tag
//! `fleet7-x22-5.2M-20261024`), so one genesis file describes the chain to
//! both clients. Absent, or anything but `true`, means disabled.

use alloy_genesis::Genesis;

/// Genesis `config` key that enables the 0x50 alternative-signature
/// (Ed25519) transaction.
pub const ALT_SIG_TX_KEY: &str = "altSigTx";

/// Genesis `config` key that makes a frame-aligned block's transactions root
/// the binary Merkle root over its frames' roots instead of the ordered MPT
/// root. A body that is not frame-aligned keeps the MPT root.
pub const FRAME_BLOCKS_KEY: &str = "frameBlocks";

/// Genesis `config` key: the first height at which a block may carry the 0x05
/// Falcon-512 transaction (`docs/spec/N42_TX_0x05.md`). Absent means never.
pub const PQ_TX_BLOCK_KEY: &str = "pqTxBlock";

/// The [`PQ_TX_BLOCK_KEY`] height, if the genesis names one. Anything but a
/// whole JSON number from 0 to 2^53-1 is an error, for the caller to refuse.
pub fn pq_tx_block(genesis: &Genesis) -> Result<Option<u64>, String> {
    match genesis.config.extra_fields.get(PQ_TX_BLOCK_KEY) {
        Some(value) => pq_tx_height(value).map(Some),
        None => Ok(None),
    }
}

/// The number of 0x05 transactions a block at height `number` with
/// `gas_limit` may hold: none before `pq_tx_block`, then one for every 80,000
/// gas of the limit.
pub fn pq_tx_limit(pq_tx_block: Option<u64>, number: u64, gas_limit: u64) -> u64 {
    match pq_tx_block {
        Some(first) if number >= first => gas_limit / 80_000,
        _ => 0,
    }
}

/// The height a [`PQ_TX_BLOCK_KEY`] value names.
pub(crate) fn pq_tx_height(value: &serde_json::Value) -> Result<u64, String> {
    value
        .as_u64()
        .filter(|height| *height < 1 << 53)
        .ok_or_else(|| {
            format!(
                "config.{PQ_TX_BLOCK_KEY} must be a whole number from 0 to 2^53-1, found {value}"
            )
        })
}

fn flag(genesis: &Genesis, key: &str) -> bool {
    genesis
        .config
        .extra_fields
        .get_deserialized::<bool>(key)
        .and_then(Result::ok)
        .unwrap_or(false)
}

/// Whether the genesis enables the 0x50 transaction. When disabled the type
/// is rejected at admission and in block validation.
pub fn alt_sig_tx_enabled(genesis: &Genesis) -> bool {
    flag(genesis, ALT_SIG_TX_KEY)
}

/// Whether the genesis enables frame blocks.
pub fn frame_blocks_enabled(genesis: &Genesis) -> bool {
    flag(genesis, FRAME_BLOCKS_KEY)
}

/// Genesis `config` key gov5 reads the consensus engine from
/// (`params.ChainConfig.Consensus`).
pub const CONSENSUS_KEY: &str = "consensus";

/// Whether the genesis describes an N42-native chain: gov5's `IsN42Native`
/// (`params/config.go:473`) — consensus `hotstuff` or `apos`, or a `hotstuff`
/// / `apos` section in the config — and every Profile-1 genesis. The same rule
/// as n42-rs `crates/chainspec/src/qmdb.rs` `is_n42_native`.
pub fn is_n42_native(genesis: &Genesis) -> bool {
    if crate::profile1::genesis_declares_profile(genesis) {
        return true;
    }
    let fields = &genesis.config.extra_fields;
    let consensus: Option<String> = fields
        .get_deserialized(CONSENSUS_KEY)
        .and_then(Result::ok);
    matches!(consensus.as_deref(), Some("hotstuff" | "apos"))
        || fields.contains_key("hotstuff")
        || fields.contains_key("apos")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn n42_native_follows_gov5() {
        let native = |config| is_n42_native(&genesis(config));
        assert!(native(serde_json::json!({ "chainId": 94, "consensus": "hotstuff" })));
        assert!(native(serde_json::json!({ "chainId": 94, "consensus": "apos" })));
        assert!(native(serde_json::json!({ "chainId": 4242, "hotstuff": { "leaderTenure": 8 } })));
        assert!(native(serde_json::json!({ "chainId": 4242, "apos": {} })));
        assert!(native(serde_json::json!({ "chainId": 4242, "n42Profile": 1 })));
        assert!(!native(serde_json::json!({ "chainId": 1 })));
        assert!(!native(serde_json::json!({ "chainId": 1, "consensus": "clique" })));
    }

    fn genesis(config: serde_json::Value) -> Genesis {
        serde_json::from_value(serde_json::json!({ "config": config, "alloc": {} })).unwrap()
    }

    #[test]
    fn flags_default_off_and_need_true() {
        let g = genesis(serde_json::json!({ "chainId": 1 }));
        assert!(!alt_sig_tx_enabled(&g));
        assert!(!frame_blocks_enabled(&g));

        let g = genesis(serde_json::json!({ "chainId": 1, "altSigTx": true, "frameBlocks": true }));
        assert!(alt_sig_tx_enabled(&g));
        assert!(frame_blocks_enabled(&g));

        // A non-boolean value is not an opt-in.
        let g = genesis(serde_json::json!({ "chainId": 1, "altSigTx": "true", "frameBlocks": 1 }));
        assert!(!alt_sig_tx_enabled(&g));
        assert!(!frame_blocks_enabled(&g));
    }
}
