//! N42 mixed production standard, Profile 1.
//!
//! `config.n42Profile = 1` in a genesis is the single switch for every rule of
//! the standard from block 0 (P2). This module owns what the switch means for
//! the chain specification:
//!
//! - [`config`]: the closed genesis key lists and value ranges (P4, AM12);
//! - [`am39`]: the configDigest that genesis `extraData` carries and the
//!   integer and key rules of the genesis file (AM39);
//! - [`header`]: the 24-element header layout and its seal (B1-B12, AM4);
//! - the genesis header itself ([`profile1_genesis_header`], A6), whose
//!   `stateRoot` is the QMDB root of the alloc (A5);
//! - the process-wide profile value ([`install_n42_profile`]) and the start-up
//!   refusal of environment overrides of consensus values (AM10 / J4).
//!
//! A genesis without `n42Profile` never reaches this module's checks and
//! keeps today's behaviour.

pub mod am39;
pub mod commit_qc;
pub mod config;
pub mod header;

pub use am39::{
    PROFILE1_CONFIG_DIGEST_MAGIC, PROFILE1_CONFIG_DIGEST_VERSION, check_profile1_extra_data,
    check_profile1_genesis_text, check_profile1_genesis_value, profile1_config_digest,
};

pub use config::{
    PROFILE_1, Profile1CommitteePool, Profile1Config, Profile1Validator, parse_dev_block_reward,
    profile1_effective_timeouts, profile1_view_timer_anchor_ms, profile1_view_timer_deadline_ms,
    profile1_view_timer_guard_ms, profile1_view_timer_margin_ms,
};
pub use header::{
    PROFILE1_EXTRA_MAGIC, PROFILE1_MAX_EXTRA_LEN, PROFILE1_REQUESTS_HASH, PROFILE1_SEAL_LEN, Profile1Extra,
    Profile1ExtraError, Profile1Header, Profile1HeaderError, Profile1SealError, profile1_extra,
};

use alloy_consensus::{EMPTY_ROOT_HASH, Header};
use alloy_genesis::Genesis;
use alloy_primitives::{B256, U256, keccak256};
use n42_twig_core::qmdb_compat::{
    QmdbCompatTree, QmdbOperation, QmdbOperationError, encode_gov5_account_value,
    gov5_account_key, gov5_storage_key,
};
use reth_chainspec::ChainSpec;
use reth_primitives_traits::SealedHeader;
use std::sync::OnceLock;

/// Why a Profile-1 genesis or start-up is refused (P4, AM10).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("profile 1 genesis: {0}")]
pub struct Profile1GenesisError(pub String);

/// The production profile a chain's genesis selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum N42Profile {
    /// Mixed production standard, Profile 1 (`config.n42Profile = 1`).
    Profile1,
}

/// Whether a parsed genesis declares a production profile at all (any value
/// of `config.n42Profile`; a value other than 1 is refused by the readers).
pub fn genesis_declares_profile(genesis: &Genesis) -> bool {
    genesis.config.extra_fields.contains_key("n42Profile")
}

/// [`genesis_declares_profile`] for the genesis file as written. Keys are
/// matched without regard to case, so that a case variant of `config` or
/// `n42Profile` reaches the Profile-1 reader and is refused there (AM39)
/// instead of loading as a plain chain.
pub fn raw_genesis_declares_profile(raw: &serde_json::Value) -> bool {
    raw.as_object().is_some_and(|root| {
        root.iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("config"))
            .filter_map(|(_, config)| config.as_object())
            .any(|config| {
                config
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("n42Profile"))
            })
    })
}

/// The profile of a parsed genesis: `None` without `n42Profile`, Profile 1
/// for a valid Profile-1 `config.hotstuff`, an error otherwise.
pub fn resolve_genesis_profile(
    genesis: &Genesis,
) -> Result<Option<(N42Profile, Profile1Config)>, Profile1GenesisError> {
    if !genesis_declares_profile(genesis) {
        return Ok(None);
    }
    Profile1Config::from_genesis(genesis).map(|config| Some((N42Profile::Profile1, config)))
}

static PROFILE: OnceLock<Option<N42Profile>> = OnceLock::new();

/// Installs the chain's profile for this process, once, at start-up and
/// before any consensus component exists. Returns the profile already in
/// force when a different one was installed or read first; the caller must
/// then refuse to start.
pub fn install_n42_profile(profile: Option<N42Profile>) -> Result<(), Option<N42Profile>> {
    let installed = *PROFILE.get_or_init(|| profile);
    if installed == profile {
        Ok(())
    } else {
        Err(installed)
    }
}

/// The profile in force in this process; `None` (no profile, today's rules)
/// in a process that installs none.
pub fn n42_profile() -> Option<N42Profile> {
    *PROFILE.get_or_init(|| None)
}

static PROFILE1_CONFIG: OnceLock<Profile1Config> = OnceLock::new();

/// Installs the Profile-1 configuration for the components that read it
/// outside the consensus service (the block size bound of the payload
/// builders and of the import check). Once, at start-up, with
/// [`install_n42_profile`]. Returns `false` when one was installed already.
pub fn install_profile1_config(config: Profile1Config) -> bool {
    PROFILE1_CONFIG.set(config).is_ok()
}

/// The installed Profile-1 configuration, on a Profile-1 node only.
pub fn profile1_config() -> Option<&'static Profile1Config> {
    (n42_profile() == Some(N42Profile::Profile1))
        .then(|| PROFILE1_CONFIG.get())
        .flatten()
}

/// AM2: the RLP size bound of a block. On Profile 1 `hotstuff.maxBlockBytes`
/// is the only bound and applies at every fork; on other chains it is
/// EIP-7934's `eth_limit` from Osaka on, none before.
pub fn block_rlp_size_limit(
    profile1_max_block_bytes: Option<u64>,
    is_osaka: bool,
    eth_limit: usize,
) -> Option<usize> {
    match profile1_max_block_bytes {
        Some(max) => Some(usize::try_from(max).unwrap_or(usize::MAX)),
        None => is_osaka.then_some(eth_limit),
    }
}

/// [`block_rlp_size_limit`] for this process.
pub fn installed_block_rlp_size_limit(is_osaka: bool, eth_limit: usize) -> Option<usize> {
    block_rlp_size_limit(
        profile1_config().map(|config| config.max_block_bytes),
        is_osaka,
        eth_limit,
    )
}

/// C1-C4: the transaction types valid on Profile 1: legacy (0x00), EIP-2930
/// (0x01), EIP-1559 (0x02) and EIP-7702 (0x04). Blob transactions (0x03,
/// C2) and every other type, 0x50 included (C4; Profile 1 has no
/// `altSigTx`), are refused.
pub fn check_profile1_tx_type(ty: u8) -> Result<(), String> {
    match ty {
        0x00 | 0x01 | 0x02 | 0x04 => Ok(()),
        0x03 => Err("profile 1 (C2): blob transactions are not valid".to_owned()),
        other => Err(format!("profile 1 (C4): transaction type {other:#04x} is not valid")),
    }
}

/// Environment variables that set or override a consensus-visible value in
/// this client. On a Profile-1 genesis a node refuses to start when any is
/// set (P3, J4, AM10). On other chains they keep their meaning.
pub const PROFILE1_FORBIDDEN_ENV: &[&str] = &[
    // A1: chain id and genesis hash come from the genesis file.
    "N42_CHAIN_ID",
    "N42_INTEROP_GENESIS_HASH",
    // A2/A3: consensus parameters and the validator set.
    "N42_CONSENSUS_CONFIG",
    "N42_VALIDATOR_COUNT",
    // A15/A22: leader schedule.
    "N42_LEADER_TENURE",
    "N42_HOTSTUFF_ROTATE_ON_TIMEOUT",
    // A16/A17: pacemaker and pacing.
    "N42_BASE_TIMEOUT_MS",
    "N42_MAX_TIMEOUT_MS",
    "N42_BLOCK_INTERVAL_MS",
    "N42_MAX_EMPTY_SKIPS",
    // A12: frame blocks are not in Profile 1.
    "N42_FRAME_BLOCKS",
    "N42_FRAME_REF_BLOCKS",
    // Checks that change what a block means.
    "N42_SKIP_STATE_ROOT",
    "N42_DEFER_STATE_ROOT",
    "N42_SKIP_TX_VERIFY",
    // A8: rewards come from the genesis.
    "N42_DAILY_BASE_REWARD_GWEI",
    "N42_MAX_REWARDS_PER_BLOCK",
    "N42_UNSTAKED_REWARD_RATIO",
    // §3: anchored ranges are enforced, no observe mode.
    "N42_SYNC_ANCHOR",
    // A13/AM19: the Round-1 vote waits for the own import; a vote released
    // on cached data is not allowed.
    "N42_COLOCATED_VOTE",
    // A13/AM19/AM41: a follower loads the leader's execution output
    // instead of executing the block, so its vote would not attest its own
    // execution (N2, v1.3.1 audit).
    "N42_SHARED_EXECUTION",
    // A10: a header carries its parent's result, so the import commits the
    // QMDB operations under the root they give and compares the carried
    // fields; neither switch has a deferred variant.
    "N42_QMDB_ADOPT_BUILT",
    "N42_LEADER_INSERT_EXECUTED",
    // E14: a key whose execution an owner runs reads the finalized tag as
    // the committed block; on Profile 1 finalized trails the head.
    "N42_EL_OWNER_RPC",
];

/// Prefixes of forbidden variables: every gov5 interop switch
/// (`N42_GOV5_LEGACY_SIGNING`, `N42_GOV5_PRAGUE_TIME`,
/// `N42_GOV5_QMDB_EXECUTION*`, `N42_GOV5_STATE_ROOT_TRUST`, …) and every
/// reward knob.
pub const PROFILE1_FORBIDDEN_ENV_PREFIXES: &[&str] = &["N42_GOV5_", "N42_REWARD_"];

/// The forbidden variables among `names`, sorted.
pub fn profile1_forbidden_env<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut found: Vec<String> = names
        .into_iter()
        .filter(|name| {
            let name = name.as_ref();
            PROFILE1_FORBIDDEN_ENV.contains(&name)
                || PROFILE1_FORBIDDEN_ENV_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .map(|name| name.as_ref().to_owned())
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// V14-4: the only `N42_*` (and `TWIG_*`) environment variables a Profile-1
/// process accepts, each with why it is safe. Every other name with those
/// prefixes refuses the start: an unlisted switch is an unreviewed mode, and
/// a denylist only ever names the ones somebody already found.
pub const PROFILE1_ALLOWED_ENV: &[(&str, &str)] = &[
    // Keys: which key this process holds, never how it signs.
    ("N42_VALIDATOR_KEY", "the member's BLS key, hex or @file"),
    (
        "N42_KEYSTORE_PATH",
        "the member's BLS key from an encrypted keystore",
    ),
    (
        "N42_KEYSTORE_PASSWORD",
        "the keystore's password, inline or @file",
    ),
    ("N42_P2P_KEY", "the libp2p identity the peers pin"),
    ("N42_FOLLOWER_MODE", "keyless, non-voting follower (AM6)"),
    // Local durable state and the AM43 operator floor.
    (
        "N42_DATA_DIR",
        "where the vote log, block journal and QMDB store live",
    ),
    ("N42_CONSENSUS_VOTE_FLOOR", "AM43 operator vote floor"),
    // Transport: who to dial and where to listen.
    ("N42_TRUSTED_PEERS", "the members' addresses to dial"),
    (
        "N42_PEER_ALLOWLIST_MEMBERS",
        "flood ruling phase 1: the members' peer ids a validator accepts",
    ),
    (
        "N42_PEER_ALLOWLIST_EXTRA",
        "flood ruling phase 1: the operator's relays a validator accepts",
    ),
    (
        "N42_PEER_ALLOWLIST_OFF",
        "1 = a validator of a test network starts without the list",
    ),
    ("N42_CONSENSUS_PORT", "consensus listen port"),
    ("N42_STARHUB_PORT", "mobile hub listen port; 0 = hub off"),
    ("N42_LISTEN_IP", "listen address"),
    ("N42_ENABLE_MDNS", "local discovery on or off"),
    ("N42_ENABLE_DHT", "DHT discovery on or off"),
    ("N42_NO_AUTO_CONNECT", "dial only the trusted peers"),
    (
        "N42_H2_IDENTIFY_PRIVATE",
        "do not advertise private addresses",
    ),
    // Observability.
    ("N42_ENABLE_HTTP_RPC", "serve the HTTP RPC"),
    ("N42_MEM_LOG_SECS", "memory log interval"),
    // Hashing kernel: byte-identical by construction (n42-twig-core simd).
    ("TWIG_NO_SIMD", "scalar blake3 for the QMDB twig hashes"),
];

/// Prefixes the allowlist governs.
const PROFILE1_GOVERNED_ENV_PREFIXES: &[&[u8]] = &[b"N42_", b"TWIG_"];

/// The names among `names` that a Profile-1 process refuses: every name with
/// a governed prefix (`N42_`, `TWIG_`) that [`PROFILE1_ALLOWED_ENV`] does not
/// list. Names are compared as bytes, so one that is not valid UTF-8 is still
/// caught (shown lossily). Sorted, without duplicates.
pub fn profile1_disallowed_env<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut found: Vec<String> = names
        .into_iter()
        .filter(|name| {
            let bytes = name.as_ref().as_encoded_bytes();
            PROFILE1_GOVERNED_ENV_PREFIXES
                .iter()
                .any(|prefix| bytes.starts_with(prefix))
                && !PROFILE1_ALLOWED_ENV
                    .iter()
                    .any(|(allowed, _)| allowed.as_bytes() == bytes)
        })
        .map(|name| name.as_ref().to_string_lossy().into_owned())
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// AM10 and V14-4: refuses when this process's environment sets any governed
/// name outside [`PROFILE1_ALLOWED_ENV`]. Names on the AM10 denylist are
/// named as such in the message.
pub fn refuse_profile1_env() -> Result<(), Profile1GenesisError> {
    refuse_profile1_env_vars(std::env::vars_os())
}

/// Allowed names whose value is fixed too: any other value refuses. A
/// reader that tests only for presence (`TWIG_NO_SIMD` takes the scalar
/// kernel for any value, even `0`) must not mean something an operator did
/// not write.
pub const PROFILE1_ALLOWED_ENV_VALUES: &[(&str, &[&str])] = &[("TWIG_NO_SIMD", &["1"])];

/// [`refuse_profile1_env`] over given `(name, value)` pairs: the allowlist
/// on the names, then [`PROFILE1_ALLOWED_ENV_VALUES`] on the values.
pub fn refuse_profile1_env_vars<I, N, V>(vars: I) -> Result<(), Profile1GenesisError>
where
    I: IntoIterator<Item = (N, V)>,
    N: AsRef<std::ffi::OsStr>,
    V: AsRef<std::ffi::OsStr>,
{
    let vars: Vec<(N, V)> = vars.into_iter().collect();
    refuse_profile1_env_names(vars.iter().map(|(name, _)| name.as_ref()))?;
    let mut bad: Vec<String> = vars
        .iter()
        .filter_map(|(name, value)| {
            let (allowed_name, values) = PROFILE1_ALLOWED_ENV_VALUES
                .iter()
                .find(|(allowed, _)| allowed.as_bytes() == name.as_ref().as_encoded_bytes())?;
            let value = value.as_ref();
            if values
                .iter()
                .any(|v| v.as_bytes() == value.as_encoded_bytes())
            {
                return None;
            }
            let accepted = values.join(", ");
            Some(format!(
                "{allowed_name}={} (accepted: {accepted})",
                value.to_string_lossy()
            ))
        })
        .collect();
    if bad.is_empty() {
        return Ok(());
    }
    bad.sort_unstable();
    Err(Profile1GenesisError(format!(
        "environment sets an allowed variable to a value a Profile 1 process does not accept (V14-4): {}",
        bad.join("; ")
    )))
}

/// [`refuse_profile1_env`] over a given list of names.
pub fn refuse_profile1_env_names<I, S>(names: I) -> Result<(), Profile1GenesisError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let found = profile1_disallowed_env(names);
    if found.is_empty() {
        return Ok(());
    }
    let forbidden = profile1_forbidden_env(found.iter());
    let mut message = format!(
        "environment sets variable(s) a Profile 1 process does not accept (V14-4 allowlist): {}",
        found.join(", ")
    );
    if !forbidden.is_empty() {
        message.push_str(&format!(
            "; of these, set a consensus value the genesis owns (J4, AM10): {}",
            forbidden.join(", ")
        ));
    }
    Err(Profile1GenesisError(message))
}

/// gov5's deterministic block-zero QMDB state of a genesis alloc: accounts
/// and non-zero storage slots in one key-sorted append batch (gov5
/// `QMDBRootComputer.ComputeRoot`). An account with nonce 0, zero balance and
/// no code writes no account leaf.
pub fn qmdb_genesis_tree(genesis: &Genesis) -> Result<QmdbCompatTree, QmdbOperationError> {
    let mut operations = Vec::new();
    for (address, account) in &genesis.alloc {
        let nonce = account.nonce.unwrap_or_default();
        let code_hash = account
            .code
            .as_ref()
            .map(|code| keccak256(code.as_ref()))
            .unwrap_or(B256::ZERO);
        let account_is_empty = nonce == 0
            && account.balance.is_zero()
            && account.code.as_ref().is_none_or(|code| code.is_empty());
        if !account_is_empty {
            operations.push(QmdbOperation {
                key: gov5_account_key(address.as_ref()),
                value: Some(encode_gov5_account_value(
                    nonce,
                    &account.balance.to_be_bytes(),
                    &code_hash.0,
                )),
            });
        }
        if let Some(storage) = &account.storage {
            for (slot, value) in storage {
                if *value == B256::ZERO {
                    continue;
                }
                operations.push(QmdbOperation {
                    key: gov5_storage_key(address.as_ref(), slot.as_ref()),
                    value: Some(value.to_vec()),
                });
            }
        }
    }
    let mut tree = QmdbCompatTree::new();
    tree.apply_sorted_ops(operations)?;
    Ok(tree)
}

/// Storage, but nonce 0 and no code, whatever the balance.
fn has_only_storage(account: &alloy_genesis::GenesisAccount) -> bool {
    account.nonce.unwrap_or_default() == 0
        && account.code.as_ref().is_none_or(|code| code.is_empty())
        && (account.storage.as_ref()).is_some_and(|storage| !storage.is_empty())
}

/// The accounts of the genesis allocation with storage, nonce 0 and no code, whatever their
/// balance. The start of a node names them;
/// [`check_profile1_alloc`] refuses those with a zero balance.
pub fn storage_without_code(
    genesis: &Genesis,
) -> impl Iterator<Item = alloy_primitives::Address> + '_ {
    (genesis.alloc.iter())
        .filter(|(_, account)| has_only_storage(account))
        .map(|(address, _)| *address)
}

/// A7 (Q-S1): no storage-only alloc entry, no zero-valued storage slot.
pub fn check_profile1_alloc(genesis: &Genesis) -> Result<(), Profile1GenesisError> {
    for (address, account) in &genesis.alloc {
        let Some(storage) = account.storage.as_ref().filter(|storage| !storage.is_empty()) else {
            continue;
        };
        if account.balance.is_zero() && has_only_storage(account) {
            return Err(Profile1GenesisError(format!(
                "alloc {address} is a storage-only entry (nonce 0, balance 0, no code; A7)"
            )));
        }
        if let Some((slot, _)) = storage.iter().find(|(_, value)| value.is_zero()) {
            return Err(Profile1GenesisError(format!(
                "alloc {address} storage slot {slot} has value 0 (A7)"
            )));
        }
    }
    Ok(())
}

/// The genesis header fields a Profile-1 genesis file may not set to
/// anything else (A6, B3): `extraData` of 32 bytes (AM39; its value is bound
/// to the configDigest by [`profile1_chain_spec`]) or, for a pre-AM39
/// vector, empty; zero difficulty, nonce and
/// mixHash, block number 0 with no parent, `gasLimit = hotstuff.gasLimit`
/// (A23), a base fee, no blob gas used.
fn check_profile1_header_fields(
    genesis: &Genesis,
    config: &Profile1Config,
) -> Result<u64, Profile1GenesisError> {
    let refuse = |message: String| Err(Profile1GenesisError(message));
    if !genesis.extra_data.is_empty() && genesis.extra_data.len() != B256::len_bytes() {
        return refuse(format!(
            "extraData must be the 32-byte configDigest (AM39), got {} bytes",
            genesis.extra_data.len()
        ));
    }
    if genesis.gas_limit != config.gas_limit {
        return refuse(format!(
            "genesis gasLimit {} differs from config.hotstuff.gasLimit {}",
            genesis.gas_limit, config.gas_limit
        ));
    }
    if genesis.difficulty != U256::ZERO {
        return refuse(format!("difficulty must be 0, got {}", genesis.difficulty));
    }
    if genesis.nonce != 0 {
        return refuse(format!("nonce must be 0, got {}", genesis.nonce));
    }
    if genesis.mix_hash != B256::ZERO {
        return refuse("mixHash must be zero".to_owned());
    }
    if genesis.number.unwrap_or_default() != 0
        || genesis.parent_hash.unwrap_or_default() != B256::ZERO
    {
        return refuse("block zero has number 0 and no parent".to_owned());
    }
    if genesis.blob_gas_used.unwrap_or_default() != 0
        || genesis.excess_blob_gas.unwrap_or_default() != 0
    {
        return refuse("blobGasUsed and excessBlobGas must be 0".to_owned());
    }
    let base_fee = genesis
        .base_fee_per_gas
        .ok_or_else(|| Profile1GenesisError("baseFeePerGas is mandatory".to_owned()))?;
    u64::try_from(base_fee)
        .map_err(|_| Profile1GenesisError(format!("baseFeePerGas {base_fee} exceeds u64")))
}

/// The Profile-1 genesis header (A6, V1): the fields of the genesis file,
/// `extraData` the configDigest (AM39);
/// `stateRoot` the QMDB root of the alloc (A5); empty-trie transactions,
/// receipts and withdrawals roots; EIP-7685's empty requests hash (AM24);
/// zero ommers hash (B3);
/// zero blob gas, parent beacon root and mobile-registry root; element 22
/// the gap; slot number 0.
pub fn profile1_genesis_header(
    genesis: &Genesis,
    config: &Profile1Config,
) -> Result<Profile1Header, Profile1GenesisError> {
    let base_fee = check_profile1_header_fields(genesis, config)?;
    check_profile1_alloc(genesis)?;
    let state_root = qmdb_genesis_tree(genesis)
        .map(|tree| B256::from(tree.root()))
        .map_err(|error| Profile1GenesisError(format!("QMDB genesis state: {error}")))?;
    Ok(Profile1Header {
        header: Header {
            parent_hash: B256::ZERO,
            ommers_hash: B256::ZERO,
            beneficiary: genesis.coinbase,
            state_root,
            transactions_root: EMPTY_ROOT_HASH,
            receipts_root: EMPTY_ROOT_HASH,
            logs_bloom: Default::default(),
            difficulty: U256::ZERO,
            number: 0,
            gas_limit: genesis.gas_limit,
            gas_used: 0,
            timestamp: genesis.timestamp,
            extra_data: genesis.extra_data.clone(),
            mix_hash: B256::ZERO,
            nonce: Default::default(),
            base_fee_per_gas: Some(base_fee),
            withdrawals_root: Some(EMPTY_ROOT_HASH),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(PROFILE1_REQUESTS_HASH),
            block_access_list_hash: None,
            slot_number: Some(0),
        },
        mobile_registry_root: B256::ZERO,
    })
}

/// The Profile-1 chain specification of a genesis file's text: the AM39 key
/// and literal rules over the bytes as written (a key repeated within one
/// object is visible only here), then [`profile1_chain_spec`]. The node's
/// `--chain` parser loads every Profile-1 genesis through this function; a
/// command that initialises a datadir or starts the node then applies
/// [`check_profile1_start_genesis`].
pub fn profile1_chain_spec_from_text(
    text: &str,
) -> Result<(ChainSpec, Profile1Config, Profile1Header), Profile1GenesisError> {
    check_profile1_genesis_text(text)?;
    let raw: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| Profile1GenesisError(format!("genesis does not parse: {error}")))?;
    profile1_chain_spec(&raw)
}

/// A Profile-1 chain specification from the genesis as written: the AM39 key
/// and literal rules, P4 over the raw JSON, then reth's chain spec of the
/// parsed genesis with its genesis header replaced by the Profile-1 header and
/// sealed with the Profile-1 hash.
///
/// AM39 at parse: a non-empty `extraData` must be exactly the configDigest of
/// the raw `config` (every field explicit); an empty one is accepted here
/// only, so that the pre-AM39 vectors (V1-V11) replay. `init` and node start
/// refuse it ([`check_profile1_start_genesis`]).
pub fn profile1_chain_spec(
    raw: &serde_json::Value,
) -> Result<(ChainSpec, Profile1Config, Profile1Header), Profile1GenesisError> {
    check_profile1_genesis_value(raw)?;
    let config = Profile1Config::from_raw_genesis(raw)?;
    // The digest of the raw config comes before alloy reads the file, so a
    // field the AM39 rules refuse is refused as such.
    let extra_written = raw
        .get("extraData")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|extra| !extra.is_empty() && extra != "0x");
    let digest = if extra_written {
        let raw_config = raw
            .get("config")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| Profile1GenesisError("genesis has no config".to_owned()))?;
        Some(profile1_config_digest(raw_config)?.0)
    } else {
        None
    };
    let genesis = parse_profile1_genesis(raw, &config)?;
    if !genesis.extra_data.is_empty() {
        let digest = digest.ok_or_else(|| {
            Profile1GenesisError("genesis extraData is not a hex string".to_owned())
        })?;
        check_profile1_extra_data(&genesis.extra_data, digest)?;
    }
    profile1_spec_of(genesis, config)
}

/// AM39: the configDigest of a parsed genesis `config` (the values the node
/// runs with, not the file text), through the same field table.
pub fn profile1_genesis_config_digest(genesis: &Genesis) -> Result<B256, Profile1GenesisError> {
    let config = serde_json::to_value(&genesis.config)
        .map_err(|error| Profile1GenesisError(format!("config does not serialise: {error}")))?;
    let config = config
        .as_object()
        .ok_or_else(|| Profile1GenesisError("config is not an object".to_owned()))?;
    profile1_config_digest(config).map(|(digest, _)| digest)
}

/// AM39 at `init` and node start: genesis `extraData` must be exactly the
/// configDigest of the parsed config; empty (a pre-AM39 genesis), another
/// length or another value refuses, before any datadir is initialised.
/// Returns the digest.
pub fn check_profile1_start_genesis(genesis: &Genesis) -> Result<B256, Profile1GenesisError> {
    let digest = profile1_genesis_config_digest(genesis)?;
    check_profile1_extra_data(&genesis.extra_data, digest)?;
    Ok(digest)
}

/// AM39 at node start: the stored block-0 header must carry the configDigest
/// of the config this node runs with (`digest`, from
/// [`check_profile1_start_genesis`]) and be the Profile-1 genesis header of
/// that genesis (`expected_hash`).
pub fn check_profile1_stored_genesis(
    stored_hash: B256,
    stored: &Header,
    digest: B256,
    expected_hash: B256,
) -> Result<(), Profile1GenesisError> {
    if stored.number != 0 {
        return Err(Profile1GenesisError(format!(
            "stored header 0 has number {}",
            stored.number
        )));
    }
    check_profile1_extra_data(&stored.extra_data, digest).map_err(|error| {
        Profile1GenesisError(format!("stored header 0 ({stored_hash}): {}", error.0))
    })?;
    if stored_hash != expected_hash {
        return Err(Profile1GenesisError(format!(
            "stored header 0 {stored_hash} is not the genesis {expected_hash} of this config"
        )));
    }
    Ok(())
}

/// AM51 rule 16: this client doesn't run a Profile-1 block earlier than the
/// genesis's `osakaTime` (built, imported or voted for). Other chains pass.
pub fn check_profile1_block_time(
    genesis: &Genesis,
    timestamp: u64,
) -> Result<(), Profile1GenesisError> {
    let osaka = genesis.config.osaka_time.unwrap_or_default();
    if timestamp < osaka && genesis_declares_profile(genesis) {
        return Err(Profile1GenesisError(format!(
            "block time {timestamp} is before config.osakaTime {osaka}: this client runs no block before it"
        )));
    }
    Ok(())
}

fn parse_profile1_genesis(
    raw: &serde_json::Value,
    config: &Profile1Config,
) -> Result<Genesis, Profile1GenesisError> {
    let genesis: Genesis = serde_json::from_value(raw.clone())
        .map_err(|error| Profile1GenesisError(format!("genesis does not parse: {error}")))?;
    if genesis.config.chain_id != config.chain_id {
        return Err(Profile1GenesisError(format!(
            "config.chainId {} does not parse as the chain id",
            config.chain_id
        )));
    }
    Ok(genesis)
}

fn profile1_spec_of(
    mut genesis: Genesis,
    config: Profile1Config,
) -> Result<(ChainSpec, Profile1Config, Profile1Header), Profile1GenesisError> {
    let header = profile1_genesis_header(&genesis, &config)?;
    // The forks up to Osaka decide the header's and the body's form, which
    // Profile 1 has from block 0 whatever `osakaTime` says (AM51 rule 15).
    let written = genesis.config.clone();
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = Some(0);
    genesis.config.prague_time = Some(0);
    genesis.config.osaka_time = Some(0);
    let mut spec = ChainSpec::from(genesis);
    spec.genesis.config = written;
    // AM1: `amsterdamTime` switches on the Amsterdam *execution* set only
    // (raised in the EVM configuration, `n42-execution`
    // `profile1_amsterdam_execution_at`). reth's Amsterdam hardfork stays off,
    // so the EIP-7928 block access list, gated on it, never runs. The EIP-8282
    // end-of-block calls are gated on its spec by evm2, so the executor factory
    // turns them off on every native chain
    // (`n42_execution::eip8282_builder_requests_active`). The genesis keeps the
    // field as written.
    spec.hardforks
        .remove(&reth_chainspec::EthereumHardfork::Amsterdam);
    spec.genesis_header = SealedHeader::new(header.header.clone(), header.hash());
    Ok((spec, config, header))
}
