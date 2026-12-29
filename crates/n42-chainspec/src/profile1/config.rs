//! The Profile-1 genesis `config` (standard §5, P2-P4, A1-A8, A15-A19, A23,
//! B15, AM8, AM12, AM16, AM22) and its closed key lists (V8 `allowed-keys.json`).
//!
//! A Profile-1 genesis is refused at start-up when `config`, `config.hotstuff`,
//! `config.hotstuff.committeePool` or a `validators[]` entry has a key outside
//! its list, misses a mandatory key, or holds a value this client does not
//! implement (P4). Every value is read from the genesis and nowhere else (P3).

use super::Profile1GenesisError as Error;
use crate::ValidatorInfo;
use alloy_genesis::Genesis;
use alloy_primitives::{Address, B256, U256};
use n42_primitives::BlsPublicKey;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// The value of `config.n42Profile` this client implements.
pub const PROFILE_1: u64 = 1;

/// `config` keys of a Profile-1 genesis (V8 `allowed-keys.json`).
pub const CONFIG_MANDATORY_KEYS: &[&str] = &[
    "amsterdamTime",
    "berlinBlock",
    "byzantiumBlock",
    "cancunTime",
    "chainId",
    "consensus",
    "constantinopleBlock",
    "eip150Block",
    "eip155Block",
    "eip158Block",
    "homesteadBlock",
    "hotstuff",
    "istanbulBlock",
    "londonBlock",
    "mergeNetsplitBlock",
    "n42Profile",
    "osakaTime",
    "petersburgBlock",
    "pragueTime",
    "shanghaiTime",
    "stateScheme",
    "terminalTotalDifficulty",
    "terminalTotalDifficultyPassed",
];
/// Optional `config` keys.
pub const CONFIG_OPTIONAL_KEYS: &[&str] = &["blobSchedule", crate::native::PQ_TX_BLOCK_KEY];
/// `config.hotstuff` keys (all mandatory).
pub const HOTSTUFF_KEYS: &[&str] = &[
    "baseTimeoutMs",
    "blockIntervalMs",
    "committeePool",
    "deferredExecutionDepth",
    "devBlockReward",
    "devFaucetAddress",
    "epochLength",
    "gasLimit",
    "leaderTenure",
    "maxBlockBytes",
    "maxTimeoutMs",
    "validators",
];
/// `config.hotstuff.committeePool` keys (all mandatory).
pub const COMMITTEE_POOL_KEYS: &[&str] = &["committeeSize", "poolSize", "rampBlocks", "seedHex"];
/// `config.hotstuff.validators[]` keys (all mandatory).
pub const VALIDATOR_KEYS: &[&str] = &["address", "blsKey"];

/// Ethereum fork fields that name the EVM rule set; each must be the JSON
/// number 0 (A4: from genesis).
const ZERO_FORK_FIELDS: &[&str] = &[
    "homesteadBlock",
    "eip150Block",
    "eip155Block",
    "eip158Block",
    "byzantiumBlock",
    "constantinopleBlock",
    "petersburgBlock",
    "istanbulBlock",
    "berlinBlock",
    "londonBlock",
    "mergeNetsplitBlock",
    "terminalTotalDifficulty",
];
/// The fork times that must be equal: blocks run under Osaka from there on
/// (AM51 rule 12).
const OSAKA_FORK_FIELDS: [&str; 4] = ["shanghaiTime", "cancunTime", "pragueTime", "osakaTime"];

/// The only `deferredExecutionDepth` this client accepts (A10, O4).
pub const PROFILE1_DEFERRED_EXECUTION_DEPTH: u64 = 1;
/// The smallest validator set (A3).
pub const PROFILE1_MIN_VALIDATORS: usize = 4;

const GWEI: u64 = 1_000_000_000;

/// `config.hotstuff.committeePool` (A19): always on, no `enabled` flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile1CommitteePool {
    pub seed: B256,
    pub pool_size: u64,
    pub committee_size: u64,
    pub ramp_blocks: u64,
}

/// One `config.hotstuff.validators[]` entry; list order is the bitmap order
/// and the leader index (A3).
#[derive(Clone, Debug)]
pub struct Profile1Validator {
    pub address: Address,
    pub bls_key: BlsPublicKey,
}

/// Every consensus-visible value of a Profile-1 chain, read from its genesis.
#[derive(Clone, Debug)]
pub struct Profile1Config {
    pub chain_id: u64,
    pub validators: Vec<Profile1Validator>,
    /// A15: views per leader, >= 1.
    pub leader_tenure: u64,
    /// A16.
    pub base_timeout_ms: u64,
    /// A16, >= `base_timeout_ms`.
    pub max_timeout_ms: u64,
    /// A17: pacing, not a timestamp step.
    pub block_interval_ms: u64,
    /// A18: views per epoch, >= 1.
    pub epoch_length: u64,
    /// A10: always 1 on this client.
    pub deferred_execution_depth: u64,
    /// A23: every header's gasLimit.
    pub gas_limit: u64,
    /// B15.
    pub max_block_bytes: u64,
    pub committee_pool: Profile1CommitteePool,
    /// A8, AM8: wei to the coinbase and to the faucet each block; a whole
    /// number of gwei, at most `u64::MAX` gwei (AM12).
    pub dev_block_reward: U256,
    /// A8, AM16: non-zero.
    pub dev_faucet_address: Address,
    /// The first height that may carry a 0x05 transaction; `None`: none may.
    pub pq_tx_block: Option<u64>,
}

fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, Error> {
    value
        .as_object()
        .ok_or_else(|| Error(format!("{path} is not an object")))
}

/// P4: `obj` holds every key of `mandatory`, and nothing outside
/// `mandatory ∪ optional`.
fn check_keys(
    obj: &Map<String, Value>,
    path: &str,
    mandatory: &[&str],
    optional: &[&str],
) -> Result<(), Error> {
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|key| !mandatory.contains(key) && !optional.contains(key))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(Error(format!(
            "{path}: field(s) not in the Profile 1 key list (unknown or legacy): {}",
            unknown.join(", ")
        )));
    }
    if let Some(missing) = mandatory.iter().find(|key| !obj.contains_key(**key)) {
        return Err(Error(format!("{path}: mandatory field \"{missing}\" missing")));
    }
    Ok(())
}

/// A JSON unsigned integer (not a string, not a float).
fn json_u64(obj: &Map<String, Value>, path: &str, key: &str) -> Result<u64, Error> {
    match obj.get(key) {
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or_else(|| Error(format!("{path}.{key} is not an unsigned 64-bit integer"))),
        Some(_) => Err(Error(format!("{path}.{key} must be a JSON number"))),
        None => Err(Error(format!("{path}: mandatory field \"{key}\" missing"))),
    }
}

fn json_str<'a>(obj: &'a Map<String, Value>, path: &str, key: &str) -> Result<&'a str, Error> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error(format!("{path}.{key} must be a JSON string")))
}

/// AM8 / AM12: a decimal string of wei, a whole number of gwei, at most
/// `u64::MAX` gwei; canonical, with no leading zero (AM39 rule 1).
pub fn parse_dev_block_reward(value: &Value) -> Result<U256, Error> {
    let Value::String(text) = value else {
        return Err(Error(
            "config.hotstuff.devBlockReward must be a decimal string of wei, not a JSON number"
                .to_owned(),
        ));
    };
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error(format!(
            "config.hotstuff.devBlockReward: string integer {text:?} is not canonical: a decimal string of wei (AM8, AM39)"
        )));
    }
    // AM39 rule 1: "0" or digits without a leading zero.
    if text.len() > 1 && text.starts_with('0') {
        return Err(Error(format!(
            "config.hotstuff.devBlockReward: string integer {text:?} is not canonical: leading zero (AM39)"
        )));
    }
    let wei = U256::from_str_radix(text, 10).map_err(|_| {
        Error(format!(
            "config.hotstuff.devBlockReward {text} exceeds 2^64-1 gwei"
        ))
    })?;
    let gwei = U256::from(GWEI);
    if wei % gwei != U256::ZERO {
        return Err(Error(format!(
            "config.hotstuff.devBlockReward {text} is not a whole number of gwei"
        )));
    }
    if wei / gwei > U256::from(u64::MAX) {
        return Err(Error(format!(
            "config.hotstuff.devBlockReward {text} exceeds 2^64-1 gwei"
        )));
    }
    Ok(wei)
}

fn parse_validators(value: &Value) -> Result<Vec<Profile1Validator>, Error> {
    let entries = value
        .as_array()
        .ok_or_else(|| Error("config.hotstuff.validators is not an array".to_owned()))?;
    if entries.len() < PROFILE1_MIN_VALIDATORS {
        return Err(Error(format!(
            "config.hotstuff.validators needs at least {PROFILE1_MIN_VALIDATORS} entries, got {}",
            entries.len()
        )));
    }
    let mut addresses = HashSet::new();
    let mut keys = HashSet::new();
    let mut validators = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let path = format!("config.hotstuff.validators[{index}]");
        let entry = object(entry, &path)?;
        check_keys(entry, &path, VALIDATOR_KEYS, &[])?;
        let address: Address = json_str(entry, &path, "address")?
            .parse()
            .map_err(|error| Error(format!("{path}.address: {error}")))?;
        let key_text = json_str(entry, &path, "blsKey")?;
        let key_bytes: [u8; 48] = key_text
            .strip_prefix("0x")
            .and_then(|hex| alloy_primitives::hex::decode(hex).ok())
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| Error(format!("{path}.blsKey is not 0x-prefixed 48-byte hex")))?;
        let bls_key = BlsPublicKey::from_bytes(&key_bytes)
            .map_err(|error| Error(format!("{path}.blsKey: {error}")))?;
        bls_key
            .validate()
            .map_err(|error| Error(format!("{path}.blsKey: {error}")))?;
        if !addresses.insert(address) {
            return Err(Error(format!("{path}: duplicate address {address}")));
        }
        if !keys.insert(key_bytes) {
            return Err(Error(format!("{path}: duplicate blsKey")));
        }
        validators.push(Profile1Validator { address, bls_key });
    }
    Ok(validators)
}

fn parse_committee_pool(value: &Value) -> Result<Profile1CommitteePool, Error> {
    let path = "config.hotstuff.committeePool";
    let pool = object(value, path)?;
    check_keys(pool, path, COMMITTEE_POOL_KEYS, &[])?;
    let seed_text = json_str(pool, path, "seedHex")?;
    let seed = seed_text
        .strip_prefix("0x")
        .filter(|hex| hex.len() == 64)
        .and_then(|hex| hex.parse::<B256>().ok())
        .ok_or_else(|| Error(format!("{path}.seedHex is not 0x-prefixed 32-byte hex")))?;
    let pool_size = json_u64(pool, path, "poolSize")?;
    let committee_size = json_u64(pool, path, "committeeSize")?;
    let ramp_blocks = json_u64(pool, path, "rampBlocks")?;
    if committee_size == 0 || committee_size > pool_size {
        return Err(Error(format!(
            "{path}: committeeSize {committee_size} must be in 1..=poolSize ({pool_size})"
        )));
    }
    Ok(Profile1CommitteePool {
        seed,
        pool_size,
        committee_size,
        ramp_blocks,
    })
}

impl Profile1Config {
    /// Reads and checks `config.hotstuff` (closed key lists, ranges). The
    /// `config`-level keys are checked by [`Self::from_raw_genesis`], which
    /// sees the file as written.
    pub fn from_hotstuff(chain_id: u64, hotstuff: &Value) -> Result<Self, Error> {
        let path = "config.hotstuff";
        let obj = object(hotstuff, path)?;
        check_keys(obj, path, HOTSTUFF_KEYS, &[])?;
        let positive = |key: &str| -> Result<u64, Error> {
            let value = json_u64(obj, path, key)?;
            if value == 0 {
                return Err(Error(format!("{path}.{key} must be >= 1")));
            }
            Ok(value)
        };
        let leader_tenure = positive("leaderTenure")?;
        let epoch_length = positive("epochLength")?;
        let base_timeout_ms = positive("baseTimeoutMs")?;
        let max_timeout_ms = positive("maxTimeoutMs")?;
        if max_timeout_ms < base_timeout_ms {
            return Err(Error(format!(
                "{path}.maxTimeoutMs {max_timeout_ms} is below baseTimeoutMs {base_timeout_ms}"
            )));
        }
        let block_interval_ms = positive("blockIntervalMs")?;
        let deferred_execution_depth = json_u64(obj, path, "deferredExecutionDepth")?;
        if deferred_execution_depth != PROFILE1_DEFERRED_EXECUTION_DEPTH {
            return Err(Error(format!(
                "{path}.deferredExecutionDepth {deferred_execution_depth} is not implemented (only {PROFILE1_DEFERRED_EXECUTION_DEPTH})"
            )));
        }
        let gas_limit = positive("gasLimit")?;
        let max_block_bytes = positive("maxBlockBytes")?;
        let dev_block_reward = parse_dev_block_reward(&obj["devBlockReward"])?;
        let dev_faucet_address: Address = json_str(obj, path, "devFaucetAddress")?
            .parse()
            .map_err(|error| Error(format!("{path}.devFaucetAddress: {error}")))?;
        if dev_faucet_address.is_zero() {
            return Err(Error(format!(
                "{path}.devFaucetAddress is mandatory and must not be the zero address"
            )));
        }
        let committee_pool = parse_committee_pool(&obj["committeePool"])?;
        let validators = parse_validators(&obj["validators"])?;
        Ok(Self {
            chain_id,
            validators,
            leader_tenure,
            base_timeout_ms,
            max_timeout_ms,
            block_interval_ms,
            epoch_length,
            deferred_execution_depth,
            gas_limit,
            max_block_bytes,
            committee_pool,
            dev_block_reward,
            dev_faucet_address,
            pq_tx_block: None,
        })
    }

    /// P4 over the genesis file as written: the closed `config` key list,
    /// the fork fields, `n42Profile`, `consensus`, `stateScheme`, then
    /// `config.hotstuff`.
    pub fn from_raw_genesis(raw: &Value) -> Result<Self, Error> {
        let root = object(raw, "genesis")?;
        let config = object(
            root.get("config")
                .ok_or_else(|| Error("genesis has no config".to_owned()))?,
            "config",
        )?;
        check_profile_field(config.get("n42Profile"))?;
        check_keys(config, "config", CONFIG_MANDATORY_KEYS, CONFIG_OPTIONAL_KEYS)?;
        for key in ZERO_FORK_FIELDS {
            match config.get(*key) {
                Some(Value::Number(number)) if number.as_u64() == Some(0) => {}
                _ => return Err(Error(format!("config.{key} must be the JSON number 0"))),
            }
        }
        // AM51: times in whole seconds; 0 is from genesis.
        let osaka = json_u64(config, "config", "osakaTime")?;
        for key in OSAKA_FORK_FIELDS {
            let time = json_u64(config, "config", key)?;
            if time != osaka {
                return Err(Error(format!(
                    "config.{key} {time} must equal config.osakaTime {osaka}"
                )));
            }
        }
        let amsterdam = json_u64(config, "config", "amsterdamTime")?;
        if osaka > amsterdam {
            return Err(Error(format!(
                "config.osakaTime {osaka} is after config.amsterdamTime {amsterdam}"
            )));
        }
        if config.get("terminalTotalDifficultyPassed") != Some(&Value::Bool(true)) {
            return Err(Error(
                "config.terminalTotalDifficultyPassed must be true".to_owned(),
            ));
        }
        if json_str(config, "config", "consensus")? != "hotstuff" {
            return Err(Error("config.consensus must be \"hotstuff\"".to_owned()));
        }
        if json_str(config, "config", "stateScheme")? != "qmdb" {
            return Err(Error("config.stateScheme must be \"qmdb\" (A5)".to_owned()));
        }
        if let Some(schedule) = config.get("blobSchedule") {
            object(schedule, "config.blobSchedule")?;
        }
        let pq_tx_block = config
            .get(crate::native::PQ_TX_BLOCK_KEY)
            .map(crate::native::pq_tx_height)
            .transpose()
            .map_err(Error)?;
        let chain_id = json_u64(config, "config", "chainId")?;
        if chain_id == 0 {
            return Err(Error("config.chainId must be >= 1".to_owned()));
        }
        Ok(Self {
            pq_tx_block,
            ..Self::from_hotstuff(chain_id, &config["hotstuff"])?
        })
    }

    /// Reads the configuration back from a genesis already parsed by alloy
    /// (the node's chain spec, checked as raw JSON by the chain-spec
    /// parser). Re-checks `n42Profile` and the whole `config.hotstuff`
    /// object, which alloy keeps verbatim.
    pub fn from_genesis(genesis: &Genesis) -> Result<Self, Error> {
        let extra = &genesis.config.extra_fields;
        check_profile_field(extra.get("n42Profile"))?;
        // A11/C4 (decision O3): 0x50 is not part of Profile 1, and A12: frame
        // blocks are not either. A Profile-1 genesis that enables either is
        // refused here, at start-up, instead of failing later on a block.
        if crate::native::alt_sig_tx_enabled(genesis) {
            return Err(Error(
                "config: \"altSigTx\" is not allowed on profile 1 (A11/C4)".to_owned(),
            ));
        }
        if crate::native::frame_blocks_enabled(genesis) {
            return Err(Error(
                "config: \"frameBlocks\" is not allowed on profile 1 (A12)".to_owned(),
            ));
        }
        let pq_tx_block = crate::native::pq_tx_block(genesis).map_err(Error)?;
        let hotstuff = extra
            .get("hotstuff")
            .ok_or_else(|| Error("config: mandatory field \"hotstuff\" missing".to_owned()))?;
        Ok(Self {
            pq_tx_block,
            ..Self::from_hotstuff(genesis.config.chain_id, hotstuff)?
        })
    }

    /// Byzantine fault tolerance `f = ⌊(n−1)/3⌋` (A3).
    pub fn fault_tolerance(&self) -> u32 {
        ((self.validators.len() - 1) / 3) as u32
    }

    /// The validator set in this client's form, genesis order.
    pub fn validator_infos(&self) -> Vec<ValidatorInfo> {
        self.validators
            .iter()
            .map(|validator| ValidatorInfo {
                address: validator.address,
                bls_public_key: validator.bls_key.clone(),
                p2p_peer_id: None,
            })
            .collect()
    }

    /// The pacemaker's `(base, max)` in ms derived from this genesis; see
    /// [`profile1_effective_timeouts`].
    pub fn effective_timeouts(&self) -> (u64, u64) {
        profile1_effective_timeouts(
            self.block_interval_ms,
            self.base_timeout_ms,
            self.max_timeout_ms,
        )
    }

    /// The consensus configuration of a Profile-1 chain: every value from
    /// the genesis (A2, A3, A16-A18). The timers are the effective ones
    /// ([`Self::effective_timeouts`]), which every pacemaker use reads.
    pub fn consensus_config(&self) -> crate::ConsensusConfig {
        let (base_timeout_ms, max_timeout_ms) = self.effective_timeouts();
        crate::ConsensusConfig {
            slot_time_ms: self.block_interval_ms,
            validator_set_size: self.validators.len() as u32,
            fault_tolerance: self.fault_tolerance(),
            base_timeout_ms,
            max_timeout_ms,
            initial_validators: self.validator_infos(),
            epoch_length: self.epoch_length,
            max_historical_epochs: crate::default_max_historical_epochs(),
        }
    }
}

/// The effective pacemaker timers of a Profile-1 chain from its genesis
/// `blockIntervalMs` (I), `baseTimeoutMs` and `maxTimeoutMs`, in ms (AM46
/// item 3, replacing AM45 item 1's base lift; the same in all three
/// clients):
///
/// - `base_eff = base`
/// - `max_eff  = max(max, 5·base_eff)`
///
/// The slot wait a view entered between two slot starts has before its
/// proposal now lives in the timer's anchor
/// ([`profile1_view_timer_anchor_ms`]), so the base no longer has to cover
/// 1.5 slots and `I` does not enter the derivation; it stays a parameter
/// because the anchor and the vectors are keyed by it. The genesis values
/// (and so the AM39 digest and the genesis hash) are unchanged; only the
/// pacemaker reads the derived pair. u64 arithmetic saturates.
pub fn profile1_effective_timeouts(
    _block_interval_ms: u64,
    base_timeout_ms: u64,
    max_timeout_ms: u64,
) -> (u64, u64) {
    let base = base_timeout_ms;
    let max = max_timeout_ms.max(base.saturating_mul(5));
    (base, max)
}

/// AM46: the follower's slot-boundary guard `δ = min(1000, floor(I/4))` in
/// ms. It belongs to the view timer only; the leader's proposal rule (A17,
/// AM27a) still means "not before entry".
pub const fn profile1_view_timer_guard_ms(block_interval_ms: u64) -> u64 {
    let quarter = block_interval_ms / 4;
    if quarter < 1000 { quarter } else { 1000 }
}

/// AM46 item 1: the instant (unix ms) a Profile-1 view timer entered at
/// `entry_ms` counts from, on the slot grid of genesis time `genesis_time`
/// (G, unix seconds) and slot length `block_interval_ms` (I):
///
/// ```text
/// sP     = P <= G ? 0 : I % 1000 == 0 ? floor((P - G)·1000 / I)
///                                     : ceil((P - G)·1000 / I)   (AM27a)
/// δ      = min(1000, floor(I / 4))
/// s      = max(sP + 1, ceil((entry + δ - G·1000) / I))
/// anchor = min(G·1000 + s·I, entry + I)
/// ```
///
/// `parent_time` is P, the header time (unix seconds) of the block the
/// member's highQC certifies at entry; `None` (the header is not held) is
/// `P = 0`, which arms at once without waiting for the header. `I = 0`
/// gives `entry` (no anchor). Always `entry <= anchor <= entry + I`.
/// Saturates instead of wrapping.
pub fn profile1_view_timer_anchor_ms(
    genesis_time: u64,
    block_interval_ms: u64,
    parent_time: Option<u64>,
    entry_ms: u64,
) -> u64 {
    if block_interval_ms == 0 {
        return entry_ms;
    }
    let interval = u128::from(block_interval_ms);
    let genesis_ms = u128::from(genesis_time) * 1000;
    let parent = parent_time.unwrap_or(0);
    let parent_slot = if parent <= genesis_time {
        0
    } else {
        let offset = u128::from(parent - genesis_time) * 1000;
        if block_interval_ms.is_multiple_of(1000) {
            offset / interval
        } else {
            offset.div_ceil(interval)
        }
    };
    let guard = u128::from(profile1_view_timer_guard_ms(block_interval_ms));
    let entry = u128::from(entry_ms);
    let entry_slot = (entry + guard)
        .saturating_sub(genesis_ms)
        .div_ceil(interval);
    let slot = (parent_slot + 1).max(entry_slot);
    let slot_start = genesis_ms.saturating_add(slot.saturating_mul(interval));
    let anchor = slot_start.min(entry + interval);
    u64::try_from(anchor).unwrap_or(u64::MAX)
}

/// AM46a item 1: the margin `m(c)` (ms) an anchored Profile-1 view timer
/// keeps after the slot anchor, for `timeout_ms = timeout(c)`:
///
/// ```text
/// m = min(T, ceil(T·I / (2·base_eff))) = min(T, (T·I + 2·base_eff − 1) / (2·base_eff))
/// ```
///
/// Integer milliseconds, the product in 128 bits. `I = 0` gives 0. A zero
/// `base_eff` (no Profile-1 genesis has one) gives `T`, the cap. It grows
/// in proportion to the back-off and is `ceil(I / 2)` at `c = 0` when
/// `base_eff >= I / 2`, the margin AM45's base lift gave.
pub fn profile1_view_timer_margin_ms(
    timeout_ms: u64,
    block_interval_ms: u64,
    base_eff_ms: u64,
) -> u64 {
    if block_interval_ms == 0 {
        return 0;
    }
    if base_eff_ms == 0 {
        return timeout_ms;
    }
    let divisor = 2 * u128::from(base_eff_ms);
    let scaled = (u128::from(timeout_ms) * u128::from(block_interval_ms)).div_ceil(divisor);
    u64::try_from(scaled).map_or(timeout_ms, |scaled| scaled.min(timeout_ms))
}

/// AM46a item 1: the deadline (unix ms) of a Profile-1 view timer armed at
/// `entry_ms` with `timeout_ms = timeout(c)` and the AM46 anchor
/// `anchor_ms` ([`profile1_view_timer_anchor_ms`], its cap `anchor <=
/// entry + I` already applied):
///
/// ```text
/// deadline = max(entry + T, anchor + m(c))
/// ```
///
/// The restart arm is the same with `T = base_eff` (`c = 0`). Never
/// earlier than the unanchored timer and never later than AM46's `anchor +
/// T`; with `base >= ceil(3I / 2)` it is `entry + T` exactly. Saturates.
pub fn profile1_view_timer_deadline_ms(
    entry_ms: u64,
    anchor_ms: u64,
    timeout_ms: u64,
    block_interval_ms: u64,
    base_eff_ms: u64,
) -> u64 {
    let margin = profile1_view_timer_margin_ms(timeout_ms, block_interval_ms, base_eff_ms);
    entry_ms
        .saturating_add(timeout_ms)
        .max(anchor_ms.saturating_add(margin))
}

/// `config.n42Profile`: the JSON number 1, nothing else (P4).
fn check_profile_field(value: Option<&Value>) -> Result<(), Error> {
    match value {
        Some(Value::Number(number)) if number.as_u64() == Some(PROFILE_1) => Ok(()),
        Some(other) => Err(Error(format!("config.n42Profile {other} is not implemented"))),
        None => Err(Error("config: mandatory field \"n42Profile\" missing".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::profile1_effective_timeouts;

    /// `(I, base, max)` and the expected `(base_eff, max_eff)`.
    type Row = ((u64, u64, u64), (u64, u64));

    /// The derivation table (AM46 item 3): `(I, base, max) -> (base_eff,
    /// max_eff)`; `I` no longer lifts the base.
    #[test]
    fn effective_timeouts_table() {
        let rows: &[Row] = &[
            // Chain 94: AM45 lifted this to (12000, 60000).
            ((8000, 6000, 30000), (6000, 30000)),
            // AM22's 8 s genesis: 5 · 24000 = 120000 lifts the max.
            ((8000, 24000, 96000), (24000, 120000)),
            // Nothing to lift.
            ((8000, 24000, 120000), (24000, 120000)),
            ((8000, 12000, 60000), (12000, 60000)),
            // The max alone is lifted.
            ((8000, 12000, 30000), (12000, 60000)),
            ((1001, 1000, 2000), (1000, 5000)),
            ((1, 1, 1), (1, 5)),
            ((0, 6000, 30000), (6000, 30000)),
            ((0, 6000, 6000), (6000, 30000)),
            ((0, 0, 0), (0, 0)),
            // Large values saturate instead of wrapping.
            ((u64::MAX, 1, 1), (1, 5)),
            ((0, u64::MAX / 4, 0), (u64::MAX / 4, u64::MAX)),
            ((0, u64::MAX, u64::MAX), (u64::MAX, u64::MAX)),
        ];
        for &((interval, base, max), expected) in rows {
            assert_eq!(
                profile1_effective_timeouts(interval, base, max),
                expected,
                "I = {interval}, base = {base}, max = {max}"
            );
        }
    }

    /// `base_eff = base` and `max_eff >= 5·base_eff >= base_eff` (unless
    /// saturated), and the configured values are never lowered, for any `I`.
    #[test]
    fn effective_timeouts_keep_the_base_and_never_lower() {
        for interval in [0u64, 1, 2, 3, 999, 1000, 7999, 8000, 8001, 12_345] {
            for base in [1u64, 500, 6000, 12_000, 24_000] {
                for max in [base, base * 2, base * 5, base * 10] {
                    let (b, m) = profile1_effective_timeouts(interval, base, max);
                    assert_eq!(b, base);
                    assert!(m >= max && m >= 5 * b);
                }
            }
        }
    }

    /// AM46 anchor edge cases beyond the shared vectors (which
    /// n42-consensus `tests/profile1_am46.rs` runs): the bounds
    /// `entry <= anchor <= entry + I`, entries before genesis, and saturation.
    #[test]
    fn view_timer_anchor_bounds() {
        use super::{profile1_view_timer_anchor_ms, profile1_view_timer_guard_ms};
        assert_eq!(profile1_view_timer_guard_ms(8000), 1000);
        assert_eq!(profile1_view_timer_guard_ms(300), 75);
        assert_eq!(profile1_view_timer_guard_ms(0), 0);
        let g = 1_700_000_000u64;
        for interval in [1u64, 3, 250, 300, 999, 1000, 7001, 8000, 12_000] {
            for parent in [
                None,
                Some(0),
                Some(g),
                Some(g + 1),
                Some(g + 800),
                Some(g + 10_000),
            ] {
                for entry in [
                    0u64,
                    g * 1000 - 5,
                    g * 1000,
                    g * 1000 + 801_500,
                    g * 1000 + 10_000_123,
                ] {
                    let anchor = profile1_view_timer_anchor_ms(g, interval, parent, entry);
                    assert!(
                        entry <= anchor && anchor <= entry + interval,
                        "I {interval}, P {parent:?}, entry {entry}: {anchor}"
                    );
                }
            }
        }
        assert_eq!(profile1_view_timer_anchor_ms(g, 0, Some(g + 800), 42), 42);
        assert_eq!(
            profile1_view_timer_anchor_ms(u64::MAX, u64::MAX, Some(u64::MAX), u64::MAX),
            u64::MAX
        );
    }
}
