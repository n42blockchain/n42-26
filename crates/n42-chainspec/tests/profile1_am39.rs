//! AM39 (V12 draft): the Profile-1 configDigest in genesis `extraData` and the
//! integer and key rules of the genesis file, over the gov5 vectors of
//! `testdata/profile1/am39` (gov5 45209592 `internal/testdata/profile1/am39`).

use alloy_primitives::B256;
use n42_chainspec::profile1::{
    Profile1Config, Profile1Header, am39, check_profile1_start_genesis,
    check_profile1_stored_genesis, profile1_chain_spec, profile1_chain_spec_from_text,
    profile1_config_digest, profile1_genesis_config_digest,
};
use reth_chainspec::ChainSpec;
use serde_json::Value;
use std::path::PathBuf;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1/am39")
}

fn text(name: &str) -> String {
    std::fs::read_to_string(dir().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn json(name: &str) -> Value {
    serde_json::from_str(&text(name)).unwrap()
}

fn b256(text: &str) -> B256 {
    text.parse().unwrap()
}

const MXA1_DIGEST: &str = "0x062330ca91e77245f8d629c1ceb3c7309bf2c765efe59a2a064aaf8156fca358";
const MXD1_DIGEST: &str = "0x133acd14036c095908ef898daae688cb3e47e8054ee5dfc1c2f40b50cd51fb8e";
const MXD2_DIGEST: &str = "0x9d4cddff7852cdbdeeaa8fbe8e9fa88c8fd46b2d454382ef32cdb45b2d97f8d3";
/// gov5 and n42-rs: the genesis hash of genesis-mxa1-am39.json.
const MXA1_AM39_HASH: &str = "0xc9fbc5b65a59f60c2f814fd6c2fda63bdef50db70149a9658f2da863bbe3ab01";

#[test]
fn digests_of_the_matrix_geneses() {
    let expected = json("expected_digests.json");
    let expected = expected.as_object().unwrap();
    assert_eq!(expected.len(), 7);
    for (name, want) in expected {
        let genesis = json(name);
        let (digest, encoding) = profile1_config_digest(genesis["config"].as_object().unwrap())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            encoding.len() as u64,
            want["encodingBytes"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(
            digest,
            b256(want["configDigest"].as_str().unwrap()),
            "{name}"
        );
        assert_eq!(&encoding[..9], b"N42P1CFG\x01", "{name}");
        eprintln!("{name}: {} bytes, configDigest {digest}", encoding.len());
    }
    // The cross-check values of the standard text.
    for (name, digest) in [
        ("genesis-mxa1.json", MXA1_DIGEST),
        ("genesis-mxa1dep.json", MXA1_DIGEST),
        ("genesis-mxa2.json", MXA1_DIGEST),
        ("genesis-mxa3.json", MXA1_DIGEST),
        ("genesis-mxa3r.json", MXA1_DIGEST),
        ("genesis-mxd1.json", MXD1_DIGEST),
        ("genesis-mxd2.json", MXD2_DIGEST),
    ] {
        let genesis = json(name);
        let (got, encoding) =
            profile1_config_digest(genesis["config"].as_object().unwrap()).unwrap();
        assert_eq!(got, b256(digest), "{name}");
        assert_eq!(encoding.len(), 779, "{name}");
    }
}

#[test]
fn the_am39_genesis_loads_with_the_digest_in_its_header() {
    let (spec, config, header) = profile1_chain_spec_from_text(&text("genesis-mxa1-am39.json"))
        .expect("genesis-mxa1-am39 loads");
    assert_eq!(
        header.header.extra_data.as_ref(),
        b256(MXA1_DIGEST).as_slice()
    );
    assert_eq!(header.hash(), b256(MXA1_AM39_HASH));
    assert_eq!(spec.genesis_hash(), b256(MXA1_AM39_HASH));
    assert_eq!(config.epoch_length, 10800);
    // The same file as a parsed value loads to the same header.
    let (_, _, again) = profile1_chain_spec(&json("genesis-mxa1-am39.json")).unwrap();
    assert_eq!(again.hash(), header.hash());
    // The header the node rebuilds from the parsed genesis at start-up.
    let rebuilt = n42_chainspec::profile1::profile1_genesis_header(&spec.genesis, &config).unwrap();
    assert_eq!(rebuilt.hash(), header.hash());
}

/// What `init` and node start do with a genesis file: parse it, then the
/// AM39 start check.
fn load_for_start(text: &str) -> Result<(ChainSpec, Profile1Config, Profile1Header), String> {
    let loaded = profile1_chain_spec_from_text(text).map_err(|error| error.to_string())?;
    check_profile1_start_genesis(&loaded.0.genesis).map_err(|error| error.to_string())?;
    Ok(loaded)
}

#[test]
fn a_pre_am39_genesis_parses_with_the_old_hash_but_does_not_start() {
    // Parse accepts empty extraData so that V1-V11 replay.
    let (spec, _, header) = profile1_chain_spec_from_text(&text("genesis-mxa1.json")).unwrap();
    let hash = header.hash().to_string();
    eprintln!("genesis-mxa1 (empty extraData): {hash}");
    assert!(
        hash.starts_with("0x2e52b4ef") && hash.ends_with("270e"),
        "{hash}"
    );
    // init and node start refuse it.
    let error = check_profile1_start_genesis(&spec.genesis)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must be the 32-byte configDigest"),
        "{error}"
    );
    // The digest of the parsed config equals the digest of the file's config.
    assert_eq!(
        profile1_genesis_config_digest(&spec.genesis).unwrap(),
        b256(MXA1_DIGEST)
    );
    assert!(load_for_start(&text("genesis-mxa1-am39.json")).is_ok());
}

#[test]
fn the_stored_header_0_must_carry_the_digest_of_the_config() {
    let (spec, _, header) = load_for_start(&text("genesis-mxa1-am39.json")).unwrap();
    let digest = check_profile1_start_genesis(&spec.genesis).unwrap();
    let hash = header.hash();
    assert!(check_profile1_stored_genesis(hash, &header.header, digest, hash).is_ok());
    // A datadir initialised from the pre-AM39 genesis (empty extraData).
    let (_, _, old) = profile1_chain_spec_from_text(&text("genesis-mxa1.json")).unwrap();
    let error = check_profile1_stored_genesis(old.hash(), &old.header, digest, hash)
        .unwrap_err()
        .to_string();
    assert!(error.contains("stored header 0"), "{error}");
    assert!(error.contains("got 0 bytes"), "{error}");
    // A datadir of another configuration (epochLength 20).
    let mxd1 = json("genesis-mxd1.json");
    let mut mxd1 = mxd1.as_object().unwrap().clone();
    mxd1["extraData"] = Value::from(MXD1_DIGEST);
    let (_, _, other) = profile1_chain_spec(&Value::Object(mxd1)).unwrap();
    let error = check_profile1_stored_genesis(other.hash(), &other.header, digest, hash)
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not the configDigest"), "{error}");
}

/// The 18 gov5 refused vectors and where this client refuses each: `parse`
/// (the `--chain` reader) or `start` (`init` and node start; empty
/// `extraData` parses so that the pre-AM39 vectors replay). Each error
/// contains gov5's text of `refused/expected_errors.json`.
const REFUSED: &[(&str, &str)] = &[
    ("empty_extra_data.json", "start"),
    ("other_config_digest.json", "parse"),
    ("extra_data_31_bytes.json", "parse"),
    ("extra_data_33_bytes.json", "parse"),
    ("epoch_length_changed.json", "parse"),
    ("missing_blob_schedule.json", "parse"),
    ("blob_schedule_extra_key.json", "parse"),
    // P4 (closed key list) refuses it before the digest's presence check,
    // as in gov5.
    ("missing_osaka_time.json", "parse"),
    ("int_double_zero.json", "parse"),
    ("int_upper_hex_prefix.json", "parse"),
    ("number_literal_2_53.json", "parse"),
    ("duplicate_key.json", "parse"),
    ("case_variant_key.json", "parse"),
    ("case_variant_key_alongside.json", "parse"),
    ("duplicate_alloc_key.json", "parse"),
    // Rule 3a (gov5 45209592).
    ("alloc_address_case_variant.json", "parse"),
    ("alloc_address_without_0x.json", "parse"),
    ("storage_slot_short_long.json", "parse"),
];

#[test]
fn every_gov5_refused_vector_is_refused() {
    let gov5 = json("refused/expected_errors.json");
    let gov5 = gov5.as_object().unwrap();
    let mut files: Vec<String> = std::fs::read_dir(dir().join("refused"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "expected_errors.json")
        .collect();
    files.sort();
    let mut mapped: Vec<String> = REFUSED.iter().map(|(name, _)| (*name).to_owned()).collect();
    mapped.sort();
    assert_eq!(files.len(), 18);
    assert_eq!(files, mapped, "every refused vector has a mapping");
    let mut gov5_names: Vec<&String> = gov5.keys().collect();
    gov5_names.sort();
    assert_eq!(gov5_names, mapped.iter().collect::<Vec<_>>());
    for (name, stage) in REFUSED {
        let text = text(&format!("refused/{name}"));
        let parsed = profile1_chain_spec_from_text(&text);
        assert_eq!(
            parsed.is_err(),
            *stage == "parse",
            "{name}: refused at {stage}"
        );
        let error = match load_for_start(&text) {
            Ok(_) => panic!("{name} was accepted"),
            Err(error) => error,
        };
        let gov5_text = gov5[*name].as_str().unwrap();
        assert!(
            error.contains(gov5_text),
            "{name}: {error} [gov5: {gov5_text}]"
        );
        eprintln!("{name} ({stage}): {error}");
    }
}

/// The AM39 genesis with one textual replacement.
fn mutated(from: &str, to: &str) -> String {
    let original = text("genesis-mxa1-am39.json");
    assert_eq!(original.matches(from).count(), 1, "{from}");
    original.replacen(from, to, 1)
}

fn refusal(text: &str) -> String {
    match load_for_start(text) {
        Ok(_) => panic!("accepted"),
        Err(error) => error,
    }
}

#[test]
fn rule_3a_alloc_and_storage_keys_compare_as_values() {
    let faucet = "0x42e9819036f61bF665D5f727E8C03121f12f586e";
    let entry = format!("    \"{faucet}\": {{\n");
    // An address case variant, and the same address without 0x.
    for other in [faucet.to_ascii_lowercase(), faucet[2..].to_owned()] {
        let error = refusal(&mutated(
            &entry,
            &format!("    \"{other}\": {{\"balance\": \"0x1\"}},\n{entry}"),
        ));
        assert!(error.contains("names the same address"), "{other}: {error}");
    }
    // A short and a long spelling of one slot.
    let slot = "        \"0x0000000000000000000000000000000000000000000000000000000000000001\": \"0x0000000000000000000000000000000000000000000000000000000000000005\"";
    let error = refusal(&mutated(
        slot,
        &format!("        \"0x1\": \"0x05\",\n{slot}"),
    ));
    assert!(error.contains("names the same storage slot"), "{error}");
    // The case-variant rule applies to account keys too.
    let error = refusal(&mutated(
        "\"balance\": \"0x33b2e3c9fd0803ce8000000\"",
        "\"Balance\": \"0x33b2e3c9fd0803ce8000000\"",
    ));
    assert!(
        error.contains("differs only in case from \"balance\""),
        "{error}"
    );
}

#[test]
fn rule_1_and_2_over_the_whole_file() {
    // A number literal above 2^53-1 anywhere, not only in config.
    let error = refusal(&mutated(
        "\"nonce\": \"0x0\"",
        "\"nonce\": 9007199254740992",
    ));
    assert!(error.contains("exceeds 2^53-1"), "{error}");
    // Rule 1 inside the blob schedule, which P4 does not type.
    let error = refusal(&mutated("\"target\": 3", "\"target\": \"03\""));
    assert!(error.contains("is not canonical"), "{error}");
    // A case variant of a top-level key and of n42Profile.
    let error = refusal(&mutated("\"extraData\"", "\"ExtraData\""));
    assert!(
        error.contains("differs only in case from \"extraData\""),
        "{error}"
    );
    let error = refusal(&mutated(
        "\"n42Profile\": 1,",
        "\"n42Profile\": 1,\n    \"N42profile\": 1,",
    ));
    assert!(
        error.contains("differs only in case from \"n42Profile\""),
        "{error}"
    );
}

#[test]
fn numbers_and_canonical_strings_encode_the_same() {
    let genesis = json("genesis-mxa1-am39.json");
    let mut config = genesis["config"].as_object().unwrap().clone();
    let (digest, _) = profile1_config_digest(&config).unwrap();
    config["hotstuff"]["epochLength"] = Value::from("0x2a30");
    config["chainId"] = Value::from("1144");
    config["blobSchedule"]["cancun"]["target"] = Value::from("0x3");
    assert_eq!(profile1_config_digest(&config).unwrap().0, digest);
    config["hotstuff"]["epochLength"] = Value::from("0x2A30");
    assert_eq!(profile1_config_digest(&config).unwrap().0, digest);
    for bad in ["0x02a30", "010800", "0X2a30", "10800.0", "1.08e4", " 10800"] {
        config["hotstuff"]["epochLength"] = Value::from(bad);
        let error = profile1_config_digest(&config).unwrap_err().to_string();
        assert!(error.contains("is not canonical"), "{bad}: {error}");
    }
    config["hotstuff"]["epochLength"] = Value::from("18446744073709551616");
    assert!(
        profile1_config_digest(&config)
            .unwrap_err()
            .to_string()
            .contains("64 bits")
    );
    // No default: a null field is a missing one.
    config["hotstuff"]["epochLength"] = Value::Null;
    let error = profile1_config_digest(&config).unwrap_err().to_string();
    assert!(
        error.contains("refused: missing hotstuff.epochLength"),
        "{error}"
    );
}

#[test]
fn an_unknown_version_or_wrong_widths_cannot_reach_the_digest() {
    // n42Profile is a u8 in the pre-image and P4 admits only 1.
    let genesis = json("genesis-mxa1-am39.json");
    let mut config = genesis["config"].as_object().unwrap().clone();
    config["n42Profile"] = Value::from(256);
    assert!(profile1_config_digest(&config).is_err());
    // A validator key of the wrong length refuses the genesis.
    let key = config["hotstuff"]["validators"][0]["blsKey"]
        .as_str()
        .unwrap()
        .to_owned();
    config["n42Profile"] = Value::from(1);
    config["hotstuff"]["validators"][0]["blsKey"] = Value::from(format!("{key}00"));
    let error = profile1_config_digest(&config).unwrap_err().to_string();
    assert!(error.contains("is not 48 bytes of hex"), "{error}");
    assert_eq!(am39::PROFILE1_CONFIG_DIGEST_VERSION, 1);
}

/// v1.4 draft V14-2 assumes that a v1.3 build refuses a Profile-2 genesis, so
/// that no chain mixes the v1.3 and ProposalV2 proposal rules. This node
/// implements configDigest version 1 and `n42Profile` 1 only. A Profile-2
/// genesis is refused at parse whichever way it is written: with
/// `n42Profile: 2`, with a digest of another encoding version in
/// `extraData`, or with both.
#[test]
fn a_profile_2_genesis_is_refused() {
    let (_, v1_encoding) = profile1_config_digest(
        json("genesis-mxa1-am39.json")["config"]
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(&v1_encoding[..9], b"N42P1CFG\x01");
    // A version-2 pre-image: the same table with the version byte raised.
    let mut v2_encoding = v1_encoding.clone();
    v2_encoding[8] = 2;
    let v2_digest = alloy_primitives::keccak256(&v2_encoding);
    let v2_extra = format!("\"extraData\": \"{v2_digest}\"");
    let v1_extra = format!("\"extraData\": \"{MXA1_DIGEST}\"");

    // n42Profile 2, extraData still the v1 digest.
    let error = refusal(&mutated("\"n42Profile\": 1,", "\"n42Profile\": 2,"));
    assert!(error.contains("n42Profile 2 is not implemented"), "{error}");
    // n42Profile 2 and a version-2 digest.
    let profile2 =
        mutated("\"n42Profile\": 1,", "\"n42Profile\": 2,").replacen(&v1_extra, &v2_extra, 1);
    let error = refusal(&profile2);
    assert!(error.contains("n42Profile 2 is not implemented"), "{error}");
    // n42Profile 1 with a version-2 digest: extraData is not this config's digest.
    let error = refusal(&mutated(&v1_extra, &v2_extra));
    assert!(
        error.contains("configDigest") || error.contains("extraData"),
        "{error}"
    );
    // The parse path alone (what `--chain` runs) refuses all three too.
    for text in [
        mutated("\"n42Profile\": 1,", "\"n42Profile\": 2,"),
        profile2,
        mutated(&v1_extra, &v2_extra),
    ] {
        assert!(profile1_chain_spec_from_text(&text).is_err());
    }
}

/// An odd number of hex digits in an alloc storage slot or value does not
/// load (alloy reads both as byte strings); the even spelling of the same
/// number does. A base fee of 2^64 is refused, 2^64 - 1 is the last accepted.
#[test]
fn odd_digit_storage_and_a_base_fee_over_u64_are_refused() {
    let slot = "        \"0x0000000000000000000000000000000000000000000000000000000000000001\": \"0x0000000000000000000000000000000000000000000000000000000000000005\"";
    let with = |entry: &str| mutated(slot, &format!("        {entry},\n{slot}"));
    assert!(load_for_start(&with(r#""0x02": "0x01""#)).is_ok());
    for entry in [r#""0x2": "0x01""#, r#""0x02": "0x1""#, r#""0x002": "0x01""#] {
        let error = refusal(&with(entry));
        eprintln!("{entry}: {error}");
        assert!(error.contains("does not parse"), "{entry}: {error}");
    }

    let base_fee = |value: Value| {
        let mut genesis = json("genesis-mxa1-am39.json");
        genesis["baseFeePerGas"] = value;
        load_for_start(&genesis.to_string())
    };
    for max in ["0xffffffffffffffff", "18446744073709551615"] {
        assert!(base_fee(Value::from(max)).is_ok(), "{max}");
    }
    for over in ["0x10000000000000000", "18446744073709551616"] {
        let error = base_fee(Value::from(over)).expect_err(over);
        eprintln!("baseFeePerGas {over}: {error}");
        assert!(error.contains("exceeds u64"), "{over}: {error}");
    }
}

/// Named: storage, nonce 0 and no code, whatever the balance.
#[test]
fn a_genesis_account_with_only_storage_is_named() {
    let named = |change: fn(&mut Value)| {
        let mut genesis = json("genesis-mxa1-am39.json");
        change(&mut genesis["alloc"]["0x00000000000000000000000000000000005107a7"]);
        let genesis = serde_json::from_value(genesis).unwrap();
        n42_chainspec::profile1::storage_without_code(&genesis).collect::<Vec<_>>()
    };
    let address = alloy_primitives::address!("0x00000000000000000000000000000000005107a7");
    assert_eq!(named(|_| ()), [address]);
    assert_eq!(named(|a| a["balance"] = "0x0".into()), [address]);
    assert!(named(|a| a["nonce"] = "0x1".into()).is_empty());
    assert!(named(|a| a["code"] = "0x60".into()).is_empty());
    assert!(named(|a| a["storage"] = serde_json::json!({})).is_empty());
}

/// The shared vector of `pqTxBlock`: without the key every byte is as before;
/// with it the version byte is 2 and the height is at the end.
#[test]
fn pq_tx_block_is_bound_by_the_digest() {
    use n42_chainspec::native::pq_tx_block;
    let vector = json("pq_config_digest.json");
    let genesis = |literal: &str| {
        let mut genesis = json("genesis-mxa1-am39.json");
        genesis["config"] = vector["config"].clone();
        if !literal.is_empty() {
            genesis["config"]["pqTxBlock"] = serde_json::from_str(literal).unwrap();
        }
        genesis
    };
    let good = vector["good"].as_array().unwrap();
    assert_eq!(good.len(), 4);
    for case in good {
        let literal = case["pqTxBlock"].as_str().unwrap();
        let mut raw = genesis(literal);
        let (digest, bytes) = profile1_config_digest(raw["config"].as_object().unwrap()).unwrap();
        assert_eq!(
            alloy_primitives::hex::encode(bytes),
            case["bytes"].as_str().unwrap(),
            "{literal}"
        );
        assert_eq!(digest, b256(case["digest"].as_str().unwrap()), "{literal}");
        raw["extraData"] = Value::from(digest.to_string());
        let (spec, _, _) = profile1_chain_spec_from_text(&raw.to_string()).unwrap();
        assert_eq!(pq_tx_block(&spec.genesis), Ok(literal.parse().ok()), "{literal}");
        assert_eq!(check_profile1_start_genesis(&spec.genesis).unwrap(), digest);
        // Another height under this digest does not start.
        raw["config"]["pqTxBlock"] = Value::from(7);
        assert!(profile1_chain_spec(&raw).is_err(), "{literal}");
    }
    let refused = vector["refused"].as_array().unwrap();
    assert_eq!(refused.len(), 7);
    for literal in refused {
        let mut raw = genesis(literal.as_str().unwrap());
        assert!(profile1_config_digest(raw["config"].as_object().unwrap()).is_err(), "{literal}");
        raw["extraData"] = Value::from("0x");
        assert!(profile1_chain_spec(&raw).is_err(), "{literal}");
    }
    let error = am39::check_profile1_genesis_text(r#"{"config":{"pqtxblock":50}}"#);
    assert!(error.is_err(), "another case is another key");
}
