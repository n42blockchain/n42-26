//! Profile-1 genesis and header vectors (V1, V8) from gov5, the byte
//! reference of the mixed production standard. The files under
//! `testdata/profile1` are verbatim copies of
//! `/data/blockchain/wr-logs/qs-scratch/profile1/vectors/{V1,V8}`.

use alloy_primitives::{B256, U256, hex};
use n42_chainspec::profile1::{
    self, Profile1Config, Profile1Header, Profile1HeaderError, config, profile1_chain_spec,
    profile1_forbidden_env,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn v1() -> Value {
    read_json(&testdata().join("V1/header_profile_v1.json"))
}

fn genesis_8s() -> Value {
    read_json(&testdata().join("V1/genesis_8s.json"))
}

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

fn hash(value: &Value) -> B256 {
    value.as_str().unwrap().parse().unwrap()
}

fn sorted(list: &[&str]) -> Vec<String> {
    let mut list: Vec<String> = list.iter().map(|key| (*key).to_owned()).collect();
    list.sort();
    list
}

fn json_list(value: &Value) -> Vec<String> {
    let mut list: Vec<String> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap().to_owned())
        .collect();
    list.sort();
    list
}

#[test]
fn closed_key_lists_equal_v8_allowed_keys() {
    let allowed = read_json(&testdata().join("V8/allowed-keys.json"));
    let pairs: [(&str, &[&str], &[&str]); 4] = [
        (
            "config",
            config::CONFIG_MANDATORY_KEYS,
            config::CONFIG_OPTIONAL_KEYS,
        ),
        ("config.hotstuff", config::HOTSTUFF_KEYS, &[]),
        (
            "config.hotstuff.committeePool",
            config::COMMITTEE_POOL_KEYS,
            &[],
        ),
        ("config.hotstuff.validators[]", config::VALIDATOR_KEYS, &[]),
    ];
    assert_eq!(allowed.as_object().unwrap().len(), pairs.len());
    for (path, mandatory, optional) in pairs {
        assert_eq!(json_list(&allowed[path]["mandatory"]), sorted(mandatory), "{path}");
        // `pqTxBlock` is younger than this vector.
        let optional: Vec<&str> = optional
            .iter()
            .copied()
            .filter(|key| *key != n42_chainspec::native::PQ_TX_BLOCK_KEY)
            .collect();
        assert_eq!(json_list(&allowed[path]["optional"]), sorted(&optional), "{path}");
    }
}

#[test]
fn genesis_8s_loads_to_the_v1_genesis_header() {
    let vector = v1();
    let (spec, config, header) = profile1_chain_spec(&genesis_8s()).expect("V1 genesis loads");

    // Field by field first, so a mismatch names the field.
    let expected = Profile1Header::decode(&bytes(&vector["genesis"]["rlp"])).unwrap();
    assert_eq!(header.header.state_root, expected.header.state_root, "stateRoot (A5)");
    assert_eq!(header.header.ommers_hash, B256::ZERO, "ommersHash (B3)");
    assert_eq!(header.header.requests_hash, expected.header.requests_hash, "requestsHash (AM24)");
    assert_eq!(header.mobile_registry_root, expected.mobile_registry_root);
    assert_eq!(header, expected);

    assert_eq!(header.encode(), bytes(&vector["genesis"]["rlp"]));
    let genesis_hash = hash(&vector["genesisHash"]);
    assert_eq!(header.hash(), genesis_hash);
    assert_eq!(hash(&vector["genesis"]["hash"]), genesis_hash);
    assert_eq!(spec.genesis_hash(), genesis_hash);
    assert_eq!(spec.chain().id(), 1144);
    // AM24: EIP-7685's sha256("") in requestsHash gives this genesis hash.
    assert_eq!(
        header.header.requests_hash,
        Some(n42_chainspec::profile1::PROFILE1_REQUESTS_HASH)
    );
    assert_eq!(
        genesis_hash,
        "0x188e9d930cfd43317416b0f65e8f98240ae686407ba806b854e98428c3b490dc"
            .parse::<B256>()
            .unwrap()
    );

    // The cause of the earlier mismatch: reth's own genesis header of the
    // same file carries the Ethereum MPT root of the alloc (0xac68dc35…),
    // not the QMDB root of A5.
    let reth_header = reth_chainspec::ChainSpec::from(spec.genesis.clone()).genesis_header().clone();
    assert!(
        format!("{:x}", reth_header.state_root).starts_with("ac68dc35"),
        "MPT root {}",
        reth_header.state_root
    );
    assert_ne!(reth_header.state_root, header.header.state_root);

    // AM22 values of the 8-second genesis.
    assert_eq!(config.chain_id, 1144);
    assert_eq!(config.block_interval_ms, 8000);
    assert_eq!(config.base_timeout_ms, 24000);
    assert_eq!(config.max_timeout_ms, 96000);
    assert_eq!(config.leader_tenure, 1);
    assert_eq!(config.epoch_length, 10800);
    assert_eq!(config.gas_limit, 480_000_000);
    assert_eq!(config.deferred_execution_depth, 1);
    assert_eq!(config.max_block_bytes, 64 << 20);
    assert_eq!(config.dev_block_reward, U256::from(1_000_000_000_000_000_000_u64));
    assert_eq!(config.validators.len(), 4);
    assert_eq!(config.fault_tolerance(), 1);
    for (validator, expected) in config.validators.iter().zip(vector["validators"].as_array().unwrap()) {
        assert_eq!(validator.address, expected["address"].as_str().unwrap().parse::<alloy_primitives::Address>().unwrap());
        assert_eq!(validator.bls_key.to_bytes().to_vec(), bytes(&expected["blsPublicKey"]));
    }
    let consensus = config.consensus_config();
    consensus.validate().unwrap();
    assert_eq!(consensus.slot_time_ms, 8000);
    assert_eq!(consensus.epoch_length, 10800);
    assert_eq!(consensus.quorum_size(), 3);
}

#[test]
fn the_parsed_genesis_reads_back_the_same_config() {
    let (spec, raw_config, _) = profile1_chain_spec(&genesis_8s()).unwrap();
    assert!(profile1::genesis_declares_profile(&spec.genesis));
    let (profile, config) = profile1::resolve_genesis_profile(&spec.genesis).unwrap().unwrap();
    assert_eq!(profile, profile1::N42Profile::Profile1);
    assert_eq!(config.leader_tenure, raw_config.leader_tenure);
    assert_eq!(config.epoch_length, raw_config.epoch_length);
    assert_eq!(config.committee_pool, raw_config.committee_pool);
}

/// The base of the V8 refused cases: gov5's provisional standard genesis.
/// `committee_pool_enabled` differs from it only by `committeePool.enabled`.
fn v8_base_genesis() -> Value {
    let mut case = read_json(&testdata().join("V8/refused/committee_pool_enabled.json"));
    let genesis = case["genesis"].take();
    let mut genesis = genesis;
    genesis["config"]["hotstuff"]["committeePool"]
        .as_object_mut()
        .unwrap()
        .remove("enabled")
        .expect("the case sets enabled");
    genesis
}

#[test]
fn the_v8_base_genesis_loads() {
    let (_, config, _) = profile1_chain_spec(&v8_base_genesis()).expect("V8 base genesis loads");
    assert_eq!(config.leader_tenure, 8);
    assert_eq!(config.epoch_length, 200);
}

#[test]
fn every_v8_refused_genesis_is_refused() {
    let mut cases: Vec<PathBuf> = std::fs::read_dir(testdata().join("V8/refused"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    cases.sort();
    assert_eq!(cases.len(), 14, "V8 has {} refused cases", cases.len());
    for path in cases {
        let case = read_json(&path);
        let name = case["case"].as_str().unwrap();
        match profile1_chain_spec(&case["genesis"]) {
            Ok(_) => panic!("V8 case {name} ({}) was accepted", case["expectedError"]),
            Err(error) => eprintln!("{name}: {error}  [gov5: {}]", case["expectedError"]),
        }
    }
}

#[test]
fn dev_block_reward_is_a_decimal_string_of_whole_gwei() {
    let parse = |value: Value| config::parse_dev_block_reward(&value);
    assert_eq!(parse(Value::from("0")).unwrap(), U256::ZERO);
    assert_eq!(
        parse(Value::from("18446744073709551615000000000")).unwrap(),
        U256::from(u64::MAX) * U256::from(1_000_000_000_u64)
    );
    assert!(parse(Value::from(1_000_000_000_000_000_000_u64)).is_err(), "JSON number");
    assert!(parse(Value::from("0x0de0b6b3a7640000")).is_err(), "hex");
    assert!(parse(Value::from("")).is_err());
    assert!(parse(Value::from("-1000000000")).is_err());
    assert!(parse(Value::from("1000000001")).is_err(), "not whole gwei");
    assert!(parse(Value::from("18446744073709551616000000000")).is_err(), "> u64::MAX gwei");
    assert!(
        parse(Value::from("1".repeat(90))).is_err(),
        "larger than U256"
    );
}

#[test]
fn profile_value_and_key_shape_are_checked_on_the_v1_genesis() {
    let refuse = |mutate: &dyn Fn(&mut Value)| {
        let mut genesis = genesis_8s();
        mutate(&mut genesis);
        profile1_chain_spec(&genesis).unwrap_err().to_string()
    };
    assert!(refuse(&|g| g["config"]["n42Profile"] = Value::from(1.0)).contains("n42Profile"));
    assert!(refuse(&|g| g["config"]["hotstuff"]["leaderTenure"] = Value::from("1")).contains("leaderTenure"));
    assert!(refuse(&|g| g["config"]["hotstuff"]["epochLength"] = Value::from(0)).contains("epochLength"));
    assert!(refuse(&|g| g["config"]["stateScheme"] = Value::from("mpt")).contains("stateScheme"));
    assert!(refuse(&|g| g["config"]["consensus"] = Value::from("clique")).contains("consensus"));
    assert!(refuse(&|g| g["config"]["terminalTotalDifficultyPassed"] = Value::from(false)).contains("terminalTotalDifficultyPassed"));
    assert!(refuse(&|g| g["mixHash"] = Value::from(format!("{:#x}", B256::repeat_byte(1)))).contains("mixHash"));
    assert!(refuse(&|g| {
        let validators = g["config"]["hotstuff"]["validators"].as_array_mut().unwrap();
        validators[3] = validators[0].clone();
    })
    .contains("duplicate"));
    assert!(refuse(&|g| g["config"]["hotstuff"]["validators"][0]["blsKey"] = Value::from("0x01")).contains("blsKey"));
}

#[test]
fn forbidden_environment_names() {
    let names = [
        "N42_LEADER_TENURE",
        "N42_HOTSTUFF_ROTATE_ON_TIMEOUT",
        "N42_BASE_TIMEOUT_MS",
        "N42_MAX_TIMEOUT_MS",
        "N42_FRAME_BLOCKS",
        "N42_FRAME_REF_BLOCKS",
        "N42_GOV5_LEGACY_SIGNING",
        "N42_GOV5_PRAGUE_TIME",
        "N42_CHAIN_ID",
        "N42_INTEROP_GENESIS_HASH",
        "N42_REWARD_EPOCH_BLOCKS",
        // Permitted bench and local knobs (J4).
        "N42_DATA_DIR",
        "N42_PARALLEL_IMPORT",
        "N42_INGEST_PORT",
        "N42_VALIDATOR_KEY",
        "RUST_LOG",
    ];
    let found = profile1_forbidden_env(names);
    assert_eq!(found.len(), 11, "{found:?}");
    assert!(!found.iter().any(|name| name == "N42_DATA_DIR" || name == "N42_VALIDATOR_KEY"));
}

/// N2 (v1.3.1 audit): shared execution makes a follower load the leader's
/// execution output instead of executing the block before it votes.
#[test]
fn shared_execution_is_forbidden() {
    assert_eq!(
        profile1_forbidden_env(["N42_SHARED_EXECUTION"]),
        vec!["N42_SHARED_EXECUTION".to_owned()]
    );
}

/// AM44 item 5: every switch that lets a voting node skip its own
/// execution before a vote, or move its head without a commit anchor, is
/// refused on Profile 1.
#[test]
fn switches_that_skip_execution_or_the_sync_anchor_are_forbidden() {
    let names = [
        // Skip or weaken the follower's own execution before its vote.
        "N42_SKIP_STATE_ROOT",
        "N42_DEFER_STATE_ROOT",
        "N42_SKIP_TX_VERIFY",
        "N42_COLOCATED_VOTE",
        "N42_SHARED_EXECUTION",
        "N42_QMDB_ADOPT_BUILT",
        "N42_LEADER_INSERT_EXECUTED",
        "N42_GOV5_STATE_ROOT_TRUST",
        "N42_GOV5_QMDB_EXECUTION",
        // Head or state without a commit anchor.
        "N42_SYNC_ANCHOR",
        "N42_GOV5_BOOTSTRAP_BUNDLE",
        "N42_GOV5_GENESIS_BOOTSTRAP",
        "N42_GOV5_REPLAY_IMPORT",
    ];
    assert_eq!(profile1_forbidden_env(names).len(), names.len());
}

#[test]
fn v1_headers_hash_seal_hash_and_seal() {
    let vector = v1();
    let keys: Vec<(BlsSecretKey, BlsPublicKey)> = vector["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|validator| {
            let secret: [u8; 32] = bytes(&validator["blsSecretKey"]).try_into().unwrap();
            let public: [u8; 48] = bytes(&validator["blsPublicKey"]).try_into().unwrap();
            let secret = BlsSecretKey::from_bytes(&secret).unwrap();
            let public = BlsPublicKey::from_bytes(&public).unwrap();
            assert_eq!(secret.public_key().to_bytes(), public.to_bytes());
            (secret, public)
        })
        .collect();
    let mut parent = hash(&vector["genesisHash"]);
    for block in vector["headers"].as_array().unwrap() {
        let name = block["name"].as_str().unwrap();
        let raw = bytes(&block["rlp"]);
        let header = Profile1Header::decode(&raw).unwrap();
        assert_eq!(header.encode(), raw, "{name} re-encodes byte for byte");
        assert_eq!(header.hash(), hash(&block["hash"]), "{name} hash");
        assert_eq!(header.header.parent_hash, parent, "{name} parent");
        assert_eq!(header.seal_hash(), hash(&block["sealHash"]), "{name} sealHash (AM4)");
        let extra = header.extra().unwrap();
        assert_eq!(extra.view, block["view"].as_u64().unwrap());
        assert_eq!(extra.seal.to_vec(), bytes(&block["seal"]), "{name} seal bytes");
        let signer = block["signerIndex"].as_u64().unwrap() as usize;
        header.verify_seal(&keys[signer].1).expect("seal verifies under the signer");
        let other = (signer + 1) % keys.len();
        assert!(header.verify_seal(&keys[other].1).is_err(), "{name} seal is not another key's");
        match block.get("qc") {
            Some(qc) => assert_eq!(extra.qc.to_vec(), bytes(&qc["ssz"]), "{name} QC bytes"),
            None => assert!(extra.qc.is_empty(), "{name} carries no QC"),
        }
        // Re-sealing with the signer's key reproduces the seal: BLS is
        // deterministic, so this pins the DST and the signed bytes.
        let mut resealed = header.clone();
        resealed.seal(&keys[signer].0).unwrap();
        assert_eq!(resealed, header, "{name} reseal");
        assert_eq!(header.header.slot_number, Some(header.header.number), "{name} B10");
        parent = header.hash();
    }
}

#[test]
fn layout_refusals_of_v1_are_decode_errors() {
    let vector = v1();
    for refusal in vector["refusals"].as_array().unwrap() {
        let name = refusal["name"].as_str().unwrap();
        let raw = bytes(&refusal["rlp"]);
        let decoded = Profile1Header::decode(&raw);
        match name {
            // rc4 V1: "requestsHash absent" (B8) drops element 21's value.
            "withdrawalsRoot absent" | "requestsHash absent" => assert!(
                matches!(decoded, Err(Profile1HeaderError::Missing { .. }) | Err(Profile1HeaderError::Field { .. })),
                "{name}: {decoded:?}"
            ),
            "element 22 present" => {
                assert_eq!(decoded, Err(Profile1HeaderError::Element22), "{name}")
            }
            _ => {
                let header = decoded.unwrap_or_else(|error| panic!("{name}: {error}"));
                assert_eq!(header.encode(), raw, "{name} re-encodes");
                assert_eq!(header.hash(), hash(&refusal["hash"]), "{name} hash");
            }
        }
    }
}

#[test]
fn a_profile1_genesis_with_alt_sig_tx_or_frame_blocks_is_refused() {
    let (spec, _, _) = profile1_chain_spec(&genesis_8s()).unwrap();
    for key in ["altSigTx", "frameBlocks"] {
        let mut genesis = spec.genesis.clone();
        genesis.config.extra_fields.insert(key.to_owned(), serde_json::json!(true));
        let error = profile1::resolve_genesis_profile(&genesis).unwrap_err();
        assert!(error.to_string().contains(key), "{key}: {error}");
        // An explicit false is the default and stays valid.
        genesis.config.extra_fields.insert(key.to_owned(), serde_json::json!(false));
        assert!(profile1::resolve_genesis_profile(&genesis).unwrap().is_some(), "{key}=false");
    }
}

#[test]
fn a_profile1_config_from_genesis_requires_the_profile_field() {
    let (spec, _, _) = profile1_chain_spec(&genesis_8s()).unwrap();
    let mut genesis = spec.genesis.clone();
    genesis.config.extra_fields.remove("n42Profile");
    assert!(Profile1Config::from_genesis(&genesis).is_err());
    assert!(!profile1::genesis_declares_profile(&genesis));
    assert!(profile1::resolve_genesis_profile(&genesis).unwrap().is_none());
}

/// AM2: on Profile 1 `hotstuff.maxBlockBytes` is the only block size bound,
/// at every fork; other chains keep the 8 MiB cap from Osaka on.
#[test]
fn profile1_block_size_bound_is_max_block_bytes() {
    use n42_chainspec::profile1::block_rlp_size_limit;
    const ETH: usize = 8 * 1024 * 1024;
    let (_, config, _) = profile1_chain_spec(&genesis_8s()).unwrap();
    assert_eq!(config.max_block_bytes, 64 * 1024 * 1024);
    let max = Some(config.max_block_bytes);
    assert_eq!(block_rlp_size_limit(max, true, ETH), Some(64 * 1024 * 1024));
    assert_eq!(block_rlp_size_limit(max, false, ETH), Some(64 * 1024 * 1024));
    assert_eq!(block_rlp_size_limit(None, true, ETH), Some(ETH));
    assert_eq!(block_rlp_size_limit(None, false, ETH), None);
    // No profile installed in this process: today's rule.
    assert_eq!(n42_chainspec::profile1::installed_block_rlp_size_limit(true, ETH), Some(ETH));
}

/// AM1 / B12: the Profile-1 chain spec carries no reth Amsterdam hardfork, even
/// though the genesis declares `amsterdamTime: 0` (the Amsterdam execution set
/// is raised in the EVM configuration instead). Everything reth gates on its
/// Amsterdam (the EIP-7928 block access list in the payload builder and
/// validator) stays off; Osaka and Prague are active from genesis.
#[test]
fn profile1_chain_spec_carries_no_reth_amsterdam() {
    use reth_chainspec::{EthereumHardfork, EthereumHardforks, Hardforks};
    let (spec, _, header) = profile1_chain_spec(&genesis_8s()).unwrap();
    assert_eq!(genesis_8s()["config"]["amsterdamTime"].as_u64(), Some(0));
    assert!(!spec.fork(EthereumHardfork::Amsterdam).active_at_timestamp(u64::MAX));
    for timestamp in [0, header.header.timestamp, header.header.timestamp + 8, u64::MAX] {
        assert!(!spec.is_amsterdam_active_at_timestamp(timestamp), "Amsterdam at {timestamp}");
        assert!(spec.is_osaka_active_at_timestamp(timestamp), "Osaka at {timestamp}");
        assert!(spec.is_prague_active_at_timestamp(timestamp), "Prague at {timestamp}");
    }
    assert!(spec.genesis_header().block_access_list_hash.is_none());
}

/// AM51: `amsterdamTime` is a whole number of seconds, 0 or later. The spec
/// and the genesis header are those of 0 but for the configDigest.
#[test]
fn amsterdam_time_is_a_time() {
    const T: u64 = 2_000_000_000;
    let mut genesis = genesis_8s();
    let digest = |genesis: &Value| {
        n42_chainspec::profile1::am39::profile1_config_digest(
            genesis["config"].as_object().unwrap(),
        )
        .unwrap()
        .1
    };
    let (from_genesis, _, header) = profile1_chain_spec(&genesis).unwrap();
    let encoded = digest(&genesis);
    genesis["config"]["amsterdamTime"] = Value::from(T);
    let (later, _, later_header) = profile1_chain_spec(&genesis).unwrap();
    assert_eq!(later_header.header, header.header);
    assert_eq!(later.genesis.config.amsterdam_time, Some(T));
    let forks = |spec: &reth_chainspec::ChainSpec| {
        spec.hardforks
            .forks_iter()
            .map(|(fork, at)| (fork.name(), at))
            .collect::<Vec<_>>()
    };
    assert_eq!(forks(&later), forks(&from_genesis));
    // The digest's pre-image differs in the field's 8 bytes only.
    let later_encoded = digest(&genesis);
    assert_eq!(later_encoded.len(), encoded.len());
    let at = encoded
        .iter()
        .zip(&later_encoded)
        .position(|(a, b)| a != b)
        .unwrap();
    // T's first non-zero byte is the field's fifth.
    assert_eq!(later_encoded[at - 4..at + 4], T.to_be_bytes());
    assert_eq!(encoded[at - 4..at + 4], [0; 8]);
    assert_eq!(encoded[at + 4..], later_encoded[at + 4..]);

    for bad in [
        Value::Null,
        Value::from("0"),
        Value::from(-1),
        Value::from(1.5),
        Value::from(true),
    ] {
        genesis["config"]["amsterdamTime"] = bad.clone();
        assert!(profile1_chain_spec(&genesis).is_err(), "{bad}");
    }
    // Osaka's time: four equal fields, not after Amsterdam's. No fork of the
    // spec moves, and no block before it is taken.
    genesis["config"]["amsterdamTime"] = Value::from(T);
    let four = ["shanghaiTime", "cancunTime", "pragueTime", "osakaTime"];
    for (osaka, taken) in [(T, true), (T - 1, true), (T + 1, false)] {
        for key in four {
            genesis["config"][key] = Value::from(osaka);
        }
        assert_eq!(profile1_chain_spec(&genesis).is_ok(), taken, "{osaka}");
    }
    for key in four {
        genesis["config"][key] = Value::from(T - 16);
    }
    let (spec, _, osaka_header) = profile1_chain_spec(&genesis).unwrap();
    assert_eq!(osaka_header.header, header.header);
    assert_eq!(forks(&spec), forks(&from_genesis));
    assert_eq!(spec.genesis.config.osaka_time, Some(T - 16));
    assert!(n42_chainspec::profile1::check_profile1_block_time(&spec.genesis, T - 17).is_err());
    assert!(n42_chainspec::profile1::check_profile1_block_time(&spec.genesis, T - 16).is_ok());
    assert!(n42_chainspec::profile1::check_profile1_block_time(&from_genesis.genesis, 0).is_ok());
    for key in four {
        let mut one = genesis.clone();
        one["config"][key] = Value::from(T - 15);
        assert!(profile1_chain_spec(&one).is_err(), "{key} alone");
    }
    for key in four {
        genesis["config"][key] = Value::from(0);
    }

    genesis["config"]
        .as_object_mut()
        .unwrap()
        .remove("amsterdamTime");
    assert!(profile1_chain_spec(&genesis).is_err(), "missing");
    genesis["config"]["glamsterdamTime"] = Value::from(T);
    assert!(profile1_chain_spec(&genesis).is_err(), "the other name");
    genesis["config"]["amsterdamTime"] = Value::from(T);
    assert!(profile1_chain_spec(&genesis).is_err(), "both names");
}

/// The full hardfork list of a Profile-1 chain spec, as reth holds it: every
/// fork a Profile-1 genesis names, active from block 0 or timestamp 0, in
/// reth's order, and nothing else. Not present (so never active): Dao,
/// MuirGlacier, ArrowGlacier and GrayGlacier (no field in a Profile-1
/// `config`), Bpo1-Bpo5 and Bogota (their keys are refused, see
/// [`a_profile1_genesis_naming_a_later_fork_is_refused`]) and Amsterdam
/// (removed, AM1: the execution set is raised in the EVM configuration; the
/// evm2 spec is asserted in n42-node's `profile1_precompile_suites.rs`).
#[test]
fn profile1_chain_spec_has_exactly_the_profile1_forks() {
    use reth_chainspec::{EthereumHardfork as F, ForkCondition, Hardforks};
    let expected: Vec<(&str, ForkCondition)> = vec![
        ("Frontier", ForkCondition::Block(0)),
        ("Homestead", ForkCondition::Block(0)),
        ("Tangerine", ForkCondition::Block(0)),
        ("SpuriousDragon", ForkCondition::Block(0)),
        ("Byzantium", ForkCondition::Block(0)),
        ("Constantinople", ForkCondition::Block(0)),
        ("Petersburg", ForkCondition::Block(0)),
        ("Istanbul", ForkCondition::Block(0)),
        ("Berlin", ForkCondition::Block(0)),
        ("London", ForkCondition::Block(0)),
        (
            "Paris",
            ForkCondition::TTD {
                activation_block_number: 0,
                fork_block: Some(0),
                total_difficulty: U256::ZERO,
            },
        ),
        ("Shanghai", ForkCondition::Timestamp(0)),
        ("Cancun", ForkCondition::Timestamp(0)),
        ("Prague", ForkCondition::Timestamp(0)),
        ("Osaka", ForkCondition::Timestamp(0)),
    ];
    for genesis in [genesis_8s(), v8_base_genesis()] {
        let (spec, _, header) = profile1_chain_spec(&genesis).unwrap();
        let forks: Vec<(&str, ForkCondition)> = spec
            .forks_iter()
            .map(|(fork, condition)| (fork.name(), condition))
            .collect();
        assert_eq!(forks, expected);

        let active = |fork: F| {
            let condition = spec.fork(fork);
            condition.active_at_block(0)
                || condition.active_at_timestamp(0)
                || condition.active_at_timestamp(header.header.timestamp)
                || condition.active_at_timestamp(u64::MAX)
                || condition.active_at_block(u64::MAX)
        };
        for fork in F::VARIANTS {
            let listed = expected.iter().any(|(name, _)| *name == fork.name());
            // Paris is a TTD fork (total difficulty 0 from block 0).
            let is_active = match fork {
                F::Paris => spec.fork(*fork).active_at_ttd(U256::ZERO, U256::ZERO),
                _ => active(*fork),
            };
            assert_eq!(is_active, listed, "{fork:?} active = {is_active}");
        }
        for fork in [
            F::Bpo1,
            F::Bpo2,
            F::Bpo3,
            F::Bpo4,
            F::Bpo5,
            F::Bogota,
            F::Amsterdam,
        ] {
            assert_eq!(spec.fork(fork), ForkCondition::Never, "{fork:?}");
        }
        // The blob parameters stay Osaka's at every time (no BPO schedule).
        use reth_chainspec::EthChainSpec;
        assert_eq!(
            spec.blob_params_at_timestamp(u64::MAX),
            spec.blob_params_at_timestamp(0)
        );
        assert_eq!(
            spec.blob_params_at_timestamp(0),
            Some(spec.blob_params.osaka),
            "Osaka's blob parameters"
        );
    }
}

/// A Profile-1 genesis naming a fork past Osaka/Amsterdam is refused: the
/// BPO and Bogota time keys, their blob-schedule entries and any key the
/// closed `config` list does not name.
#[test]
fn a_profile1_genesis_naming_a_later_fork_is_refused() {
    let refused = |genesis: &Value, what: &str| {
        let error = profile1_chain_spec(genesis)
            .err()
            .unwrap_or_else(|| panic!("{what} accepted"));
        println!("{what}: {error}");
        error.to_string()
    };
    for key in [
        "bpo1Time",
        "bpo2Time",
        "bpo3Time",
        "bpo4Time",
        "bpo5Time",
        "bogotaTime",
        "verkleTime",
        "pragueBlock",
        "futureForkTime",
        "daoForkBlock",
        "muirGlacierBlock",
        "arrowGlacierBlock",
        "grayGlacierBlock",
    ] {
        for value in [serde_json::json!(0), serde_json::json!(u64::MAX)] {
            let mut genesis = genesis_8s();
            genesis["config"][key] = value.clone();
            let error = refused(&genesis, &format!("config.{key} = {value}"));
            assert!(error.contains(key), "config.{key}: refused for {error}");
        }
    }
    // A blob-schedule entry for a later fork names no activation, so the
    // chain-spec parser (which also replays the pre-AM39 vectors, extraData
    // empty) takes it; the AM39 configDigest refuses it, at `init` and node
    // start and at parse once extraData carries a digest.
    for fork in ["bpo1", "bpo2", "bpo5", "amsterdam", "bogota"] {
        let mut genesis = genesis_8s();
        genesis["config"]["blobSchedule"][fork] =
            genesis["config"]["blobSchedule"]["osaka"].clone();
        let what = format!("config.blobSchedule.{fork}");
        let (spec, _, _) = profile1_chain_spec(&genesis)
            .unwrap_or_else(|e| panic!("{what}: the pre-AM39 parse refuses it now ({e})"));
        let error = profile1::check_profile1_start_genesis(&spec.genesis)
            .err()
            .unwrap_or_else(|| panic!("{what} accepted at start"));
        println!("{what}: parsed (extraData empty), refused at start: {error}");
        let digest = profile1::am39::profile1_config_digest(genesis["config"].as_object().unwrap());
        assert!(digest.is_err(), "{what}: AM39 digest of the config");
        genesis["extraData"] = serde_json::json!(format!("0x{}", "11".repeat(32)));
        let error = refused(&genesis, &format!("{what} with a written extraData"));
        assert!(
            error.contains("blobSchedule"),
            "{what}: refused for {error}"
        );
    }
    // The unchanged genesis loads (the refusals above are the keys').
    assert!(profile1_chain_spec(&genesis_8s()).is_ok());
}
