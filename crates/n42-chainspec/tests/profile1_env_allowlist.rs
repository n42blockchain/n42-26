//! V14-4: a Profile-1 process accepts only the `N42_*` / `TWIG_*` names on
//! its allowlist. The names below are the ones the v1.3.1 pin (1e35881)
//! accepted although they change execution, state, block building or keys
//! (n42-26 audit `n42-26-pin-1e35881-forbidden-modes.md`, section 1).

use n42_chainspec::profile1::{
    PROFILE1_ALLOWED_ENV, PROFILE1_FORBIDDEN_ENV, profile1_disallowed_env, profile1_forbidden_env,
    refuse_profile1_env_names,
};

/// Names the denylist missed: live on Profile 1 at the pin.
const LIVE_AT_THE_PIN: &[&str] = &[
    "N42_FAST_TRANSFER",
    "N42_PARALLEL_IMPORT",
    "N42_PARALLEL_IMPORT_PARENT_WAIT_MS",
    "N42_BATCH_DIRECT_TRANSFER",
    "N42_BATCH_FAST_TRANSFER",
    "N42_MERGE_PREFAULT",
    "N42_QMDB_READS",
    "N42_QMDB_REBASE_BLOCKS",
    "N42_BUILDER_QMDB_ROOT",
    "N42_COMPACT_BLOCK",
    "N42_SENDER_SHARDED_DRAIN",
    "N42_EXECUTION_LANES",
    "N42_BUILD_ON_SEAL",
    "N42_BUILD_ON_OUTPUT",
    "N42_BUILD_AHEAD_DEPTH",
    "N42_FINALIZE_ON_TIP_CHAIN",
    "N42_ASYNC_FINALIZE_FCU",
    "N42_FAST_PROPOSE",
    "N42_MIN_PROPOSE_DELAY_MS",
    "N42_BUILDER_WARMUP_MS",
    "N42_STARTUP_DELAY_MS",
    "N42_IDLE_BLOCK_WAIT_MS",
    "N42_MAX_UNPERSISTED_TXS",
    "N42_BACKLOG_WAIT_MS",
    "N42_PAYLOAD_PRECACHE",
    "N42_INGEST_PORT",
    "N42_INJECT_PORT",
    "N42_INGEST_BIND",
    "N42_INGEST_VERIFY",
    "N42_INGEST_SHARD",
    "N42_BENCH_UNSAFE",
    "N42_QUALIFICATION_ABORT_AT",
    "N42_ALLOW_DETERMINISTIC_P2P",
    "N42_OBSERVER_MODE",
    "N42_ADMIN_TOKEN",
    "N42_BLOCK_JOURNAL",
];

/// What the member start scripts set (audit section 3).
const MEMBER_START: &[&str] = &[
    "N42_VALIDATOR_KEY",
    "N42_P2P_KEY",
    "N42_TRUSTED_PEERS",
    "N42_DATA_DIR",
    "N42_CONSENSUS_PORT",
    "N42_STARHUB_PORT",
    "N42_LISTEN_IP",
    "N42_ENABLE_MDNS",
    "N42_ENABLE_DHT",
    "N42_MEM_LOG_SECS",
    "N42_CONSENSUS_VOTE_FLOOR",
    "N42_H2_IDENTIFY_PRIVATE",
    "N42_NO_AUTO_CONNECT",
    "N42_PEER_ALLOWLIST_MEMBERS",
    "N42_PEER_ALLOWLIST_EXTRA",
    "N42_PEER_ALLOWLIST_OFF",
    "TWIG_NO_SIMD",
    "RUST_LOG",
    "PATH",
    "HOME",
];

#[test]
fn a_member_start_is_accepted() {
    assert_eq!(profile1_disallowed_env(MEMBER_START), Vec::<String>::new());
    refuse_profile1_env_names(MEMBER_START).unwrap();
}

#[test]
fn every_allowed_name_is_accepted_and_reasoned() {
    let names: Vec<&str> = PROFILE1_ALLOWED_ENV.iter().map(|(name, _)| *name).collect();
    assert!(profile1_disallowed_env(&names).is_empty());
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "duplicate allowed name");
    for (name, reason) in PROFILE1_ALLOWED_ENV {
        assert!(
            name.starts_with("N42_") || name.starts_with("TWIG_"),
            "{name}"
        );
        assert!(!reason.trim().is_empty(), "{name} has no reason");
        assert!(
            profile1_forbidden_env([name]).is_empty(),
            "{name} is on the AM10 denylist"
        );
    }
}

#[test]
fn the_switches_the_denylist_missed_are_refused() {
    let found = profile1_disallowed_env(LIVE_AT_THE_PIN);
    assert_eq!(found.len(), LIVE_AT_THE_PIN.len(), "{found:?}");
    for name in LIVE_AT_THE_PIN {
        assert!(
            profile1_forbidden_env([name]).is_empty(),
            "{name} was on the denylist already"
        );
        let error = refuse_profile1_env_names(["N42_DATA_DIR", name]).unwrap_err();
        assert!(error.0.contains(name), "{error:?}");
        assert!(!error.0.contains("N42_DATA_DIR"), "{error:?}");
    }
}

#[test]
fn every_denylisted_name_is_still_refused() {
    let found = profile1_disallowed_env(PROFILE1_FORBIDDEN_ENV);
    assert_eq!(found.len(), PROFILE1_FORBIDDEN_ENV.len());
    for name in ["N42_GOV5_ANYTHING", "N42_REWARD_ANYTHING"] {
        assert_eq!(profile1_disallowed_env([name]), vec![name.to_owned()]);
    }
    let error =
        refuse_profile1_env_names(["N42_SHARED_EXECUTION", "N42_FAST_TRANSFER"]).unwrap_err();
    assert!(
        error.0.contains("J4, AM10): N42_SHARED_EXECUTION"),
        "{error:?}"
    );
}

#[test]
fn an_unknown_name_with_a_governed_prefix_is_refused() {
    for name in ["N42_", "N42_NOT_A_KNOB", "TWIG_", "TWIG_FORCE_AVX512"] {
        assert_eq!(
            profile1_disallowed_env([name]),
            vec![name.to_owned()],
            "{name}"
        );
    }
    // Other prefixes and near misses are not governed.
    for name in [
        "RUST_LOG",
        "RUST_BACKTRACE",
        "PATH",
        "n42_fast_transfer",
        "XN42_FAST",
    ] {
        assert!(profile1_disallowed_env([name]).is_empty(), "{name}");
    }
    // A value does not matter, only the name: an allowed name stays allowed
    // and an unlisted one is refused whatever it is set to.
    assert!(profile1_disallowed_env(["N42_DATA_DIR"]).is_empty());
}

#[cfg(unix)]
#[test]
fn a_name_that_is_not_utf8_is_still_refused() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let name = OsStr::from_bytes(b"N42_FAST\xffTRANSFER");
    let found = profile1_disallowed_env([name]);
    assert_eq!(found.len(), 1);
    assert!(found[0].starts_with("N42_FAST"));
    assert!(refuse_profile1_env_names([name]).is_err());
}

#[test]
fn twig_no_simd_is_accepted_only_as_1() {
    use n42_chainspec::profile1::refuse_profile1_env_vars;
    refuse_profile1_env_vars([("TWIG_NO_SIMD", "1"), ("N42_DATA_DIR", "/x")]).unwrap();
    for value in ["0", "", "true", "yes", "1 "] {
        let error = refuse_profile1_env_vars([("TWIG_NO_SIMD", value)]).unwrap_err();
        assert!(error.0.contains("TWIG_NO_SIMD="), "{value:?}: {error:?}");
    }
    // Other allowed names keep any value; names are still checked first.
    refuse_profile1_env_vars([("N42_ENABLE_DHT", "0"), ("N42_ENABLE_MDNS", "1")]).unwrap();
    let error = refuse_profile1_env_vars([("N42_FAST_TRANSFER", "1")]).unwrap_err();
    assert!(error.0.contains("N42_FAST_TRANSFER"), "{error:?}");
}
