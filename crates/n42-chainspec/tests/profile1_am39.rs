//! AM39 (V12 draft): the Profile-1 configDigest in genesis `extraData` and the
//! integer and key rules of the genesis file, over the gov5 vectors of
//! `testdata/profile1/am39` (gov5 83fe2597 `internal/testdata/profile1/am39`).

use alloy_primitives::B256;
use n42_chainspec::profile1::{
    am39, profile1_chain_spec, profile1_chain_spec_from_text, profile1_chain_spec_pre_am39,
    profile1_config_digest,
};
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

#[test]
fn the_pre_am39_genesis_has_the_old_hash_and_is_refused_by_the_node_loader() {
    let (_, _, header) = profile1_chain_spec_pre_am39(&json("genesis-mxa1.json")).unwrap();
    let hash = header.hash().to_string();
    eprintln!("genesis-mxa1 (empty extraData): {hash}");
    assert!(
        hash.starts_with("0x2e52b4ef") && hash.ends_with("270e"),
        "{hash}"
    );
    let error = profile1_chain_spec_from_text(&text("genesis-mxa1.json"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must be the 32-byte configDigest"),
        "{error}"
    );
    // The pre-AM39 reader refuses the AM39 genesis (its extraData is not empty).
    assert!(profile1_chain_spec_pre_am39(&json("genesis-mxa1-am39.json")).is_err());
}

/// Every gov5 refused vector, with the text this client refuses it with.
/// Each also contains gov5's text of `refused/expected_errors.json`.
const REFUSED: &[(&str, &str)] = &[
    ("empty_extra_data.json", "must be the 32-byte configDigest"),
    ("other_config_digest.json", "is not the configDigest"),
    ("extra_data_31_bytes.json", "got 31 bytes"),
    ("extra_data_33_bytes.json", "got 33 bytes"),
    ("epoch_length_changed.json", "is not the configDigest"),
    (
        "missing_blob_schedule.json",
        "refused: missing blobSchedule",
    ),
    ("blob_schedule_extra_key.json", "key \"bpo1\" refused"),
    // P4 (closed key list) refuses it before the digest's presence check,
    // as in gov5.
    (
        "missing_osaka_time.json",
        "mandatory field \"osakaTime\" missing",
    ),
    (
        "int_double_zero.json",
        "devBlockReward: string integer \"00\" is not canonical",
    ),
    (
        "int_upper_hex_prefix.json",
        "devBlockReward: string integer \"0X1f\" is not canonical",
    ),
    (
        "number_literal_2_53.json",
        "JSON number 9007199254740992 exceeds 2^53-1",
    ),
    (
        "duplicate_key.json",
        "config.hotstuff: duplicate key \"epochLength\" refused",
    ),
    (
        "case_variant_key.json",
        "config.hotstuff: key \"EpochLength\" differs only in case from \"epochLength\"",
    ),
    (
        "case_variant_key_alongside.json",
        "config: key \"ChainId\" differs only in case from \"chainId\"",
    ),
    ("duplicate_alloc_key.json", "alloc: duplicate key"),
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
    assert_eq!(files, mapped, "every refused vector has a mapping");
    for (name, want) in REFUSED {
        assert!(gov5.contains_key(*name), "{name} is a gov5 case");
        let error = profile1_chain_spec_from_text(&text(&format!("refused/{name}")))
            .err()
            .unwrap_or_else(|| panic!("{name} was accepted"))
            .to_string();
        assert!(error.contains(want), "{name}: {error}");
        let gov5_text = gov5[*name].as_str().unwrap();
        assert!(
            error.contains(gov5_text),
            "{name}: {error} [gov5: {gov5_text}]"
        );
        eprintln!("{name}: {error}  [gov5: {}]", gov5[*name]);
    }
}

/// The AM39 genesis with one textual replacement.
fn mutated(from: &str, to: &str) -> String {
    let original = text("genesis-mxa1-am39.json");
    assert_eq!(original.matches(from).count(), 1, "{from}");
    original.replacen(from, to, 1)
}

fn refusal(text: &str) -> String {
    match profile1_chain_spec_from_text(text) {
        Ok(_) => panic!("accepted"),
        Err(error) => error.to_string(),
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
        assert!(error.contains("name the same address"), "{other}: {error}");
    }
    // A short and a long spelling of one slot.
    let slot = "        \"0x0000000000000000000000000000000000000000000000000000000000000001\": \"0x0000000000000000000000000000000000000000000000000000000000000005\"";
    let error = refusal(&mutated(
        slot,
        &format!("        \"0x1\": \"0x05\",\n{slot}"),
    ));
    assert!(error.contains("name the same slot"), "{error}");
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
