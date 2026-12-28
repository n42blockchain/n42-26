//! The node's `--chain` parser.
//!
//! A genesis file whose `config` carries `n42Profile` is a production-profile
//! chain: it is checked as written (the AM39 key and literal rules over the
//! file's bytes, closed key lists, P4, `extraData` equal to the AM39
//! configDigest when it is not empty) and its genesis header is the Profile-1 header (A6), so every
//! subcommand (`init`, `node`, `db`, …) sees the standard genesis hash. Any
//! other value (`dev`, a named chain, a genesis without the field) goes to
//! reth's Ethereum parser unchanged.

use reth_chainspec::ChainSpec;
use reth_cli::chainspec::ChainSpecParser;
use reth_ethereum_cli::chainspec::EthereumChainSpecParser;
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub(crate) struct N42ChainSpecParser;

/// The genesis text and JSON behind a `--chain` value, when it is a file
/// path or inline JSON (reth's `parse_genesis` order: a readable path first).
fn raw_genesis(value: &str) -> Option<(String, serde_json::Value)> {
    let text = match std::fs::read_to_string(value) {
        Ok(text) => text,
        Err(_) if value.contains('{') => value.to_owned(),
        Err(_) => return None,
    };
    let raw = serde_json::from_str(&text).ok()?;
    Some((text, raw))
}

impl ChainSpecParser for N42ChainSpecParser {
    type ChainSpec = ChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = EthereumChainSpecParser::SUPPORTED_CHAINS;

    fn parse(value: &str) -> eyre::Result<Arc<ChainSpec>> {
        if !EthereumChainSpecParser::SUPPORTED_CHAINS.contains(&value)
            && let Some((text, raw)) = raw_genesis(value)
            && n42_chainspec::profile1::raw_genesis_declares_profile(&raw)
        {
            let (spec, _, _) = n42_chainspec::profile1::profile1_chain_spec_from_text(&text)
                .map_err(|error| eyre::eyre!("refusing genesis {value}: {error}"))?;
            return Ok(Arc::new(spec));
        }
        let spec = EthereumChainSpecParser::parse(value)?;
        n42_chainspec::native::pq_tx_block(&spec.genesis)
            .map_err(|error| eyre::eyre!("refusing genesis {value}: {error}"))?;
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn v1_genesis() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/n42-chainspec/testdata/profile1/V1/genesis_8s.json")
    }

    fn am39_genesis() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/n42-chainspec/testdata/profile1/am39/genesis-mxa1-am39.json")
    }

    fn am39_text() -> String {
        std::fs::read_to_string(am39_genesis()).unwrap()
    }

    #[test]
    fn a_bad_pq_tx_block_refuses_the_start() {
        let genesis = |height: &str| {
            format!(
                r#"{{"config":{{"chainId":4242,"pqTxBlock":{height}}},"difficulty":"0x0","gasLimit":"0x1c9c380","alloc":{{}}}}"#
            )
        };
        assert!(N42ChainSpecParser::parse(&genesis("50")).is_ok());
        for bad in ["\"50\"", "null", "-1", "50.0", "9007199254740992"] {
            assert!(N42ChainSpecParser::parse(&genesis(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_profile1_file_gets_the_standard_genesis_hash() {
        let spec = N42ChainSpecParser::parse(am39_genesis().to_str().unwrap()).unwrap();
        assert_eq!(
            spec.genesis_hash(),
            "0xc9fbc5b65a59f60c2f814fd6c2fda63bdef50db70149a9658f2da863bbe3ab01"
                .parse::<alloy_primitives::B256>()
                .unwrap()
        );
        assert_eq!(spec.chain().id(), 1144);
    }

    #[test]
    fn a_pre_am39_profile1_file_parses_with_its_old_hash() {
        // AM39: empty extraData parses (V1-V11 replay); `init` and node
        // start refuse it (`refuse_pre_am39_profile1_start` in main).
        let spec = N42ChainSpecParser::parse(v1_genesis().to_str().unwrap()).unwrap();
        assert_eq!(
            spec.genesis_hash(),
            "0x188e9d930cfd43317416b0f65e8f98240ae686407ba806b854e98428c3b490dc"
                .parse::<alloy_primitives::B256>()
                .unwrap()
        );
        assert!(n42_chainspec::profile1::check_profile1_start_genesis(&spec.genesis).is_err());
    }

    #[test]
    fn a_wrong_non_empty_extra_data_is_refused_at_parse() {
        let text = am39_text().replacen(
            "0x062330ca91e77245f8d629c1ceb3c7309bf2c765efe59a2a064aaf8156fca358",
            "0x133acd14036c095908ef898daae688cb3e47e8054ee5dfc1c2f40b50cd51fb8e",
            1,
        );
        let error = N42ChainSpecParser::parse(&text).unwrap_err();
        assert!(
            error.to_string().contains("is not the configDigest"),
            "{error}"
        );
    }

    #[test]
    fn a_profile1_file_with_an_unknown_key_is_refused() {
        let mut raw: serde_json::Value = serde_json::from_str(&am39_text()).unwrap();
        raw["config"]["frameBlocks"] = true.into();
        let error = N42ChainSpecParser::parse(&raw.to_string()).unwrap_err();
        assert!(error.to_string().contains("frameBlocks"), "{error}");
    }

    #[test]
    fn a_duplicate_key_in_the_file_is_refused() {
        // serde_json keeps one of two equal keys; the parser sees the text.
        let text = am39_text().replacen(
            "\"epochLength\": 10800,",
            "\"epochLength\": 10800,\n      \"epochLength\": 10800,",
            1,
        );
        let error = N42ChainSpecParser::parse(&text).unwrap_err();
        assert!(
            error.to_string().contains("duplicate key \"epochLength\""),
            "{error}"
        );
    }

    #[test]
    fn a_case_variant_of_n42_profile_is_refused_not_loaded_as_a_plain_chain() {
        let text = am39_text().replacen("\"n42Profile\"", "\"N42Profile\"", 1);
        let error = N42ChainSpecParser::parse(&text).unwrap_err();
        assert!(
            error.to_string().contains("differs only in case"),
            "{error}"
        );
    }

    #[test]
    fn other_chains_parse_as_before() {
        for value in ["dev", "mainnet"] {
            assert_eq!(
                N42ChainSpecParser::parse(value).unwrap().genesis_hash(),
                EthereumChainSpecParser::parse(value).unwrap().genesis_hash()
            );
        }
        let plain = r#"{"config":{"chainId":4242,"hotstuff":{"leaderTenure":8}},"alloc":{},"gasLimit":"0x1c9c380"}"#;
        assert_eq!(
            N42ChainSpecParser::parse(plain).unwrap().genesis_hash(),
            EthereumChainSpecParser::parse(plain).unwrap().genesis_hash()
        );
    }
}
