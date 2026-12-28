pub mod native;
pub mod profile1;

use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, Bytes, U256, address, bytes};
use libp2p::PeerId;
use n42_primitives::BlsPublicKey;
use reth_chainspec::{Chain, ChainSpec, ChainSpecBuilder};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

/// N42 consensus-specific configuration, separate from the EVM chain spec.
/// This holds parameters that are unique to the HotStuff-2 consensus.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConsensusConfig {
    /// Slot duration in milliseconds.
    pub slot_time_ms: u64,
    /// Number of validators in the initial set.
    pub validator_set_size: u32,
    /// Byzantine fault tolerance threshold: f = (validator_set_size - 1) / 3
    pub fault_tolerance: u32,
    /// Base timeout for pacemaker in milliseconds.
    pub base_timeout_ms: u64,
    /// Maximum timeout for pacemaker in milliseconds.
    pub max_timeout_ms: u64,
    /// Initial validator public keys.
    pub initial_validators: Vec<ValidatorInfo>,
    /// Number of views per epoch (0 = epochs disabled, static validator set).
    /// When > 0, validator set can change at epoch boundaries.
    #[serde(default)]
    pub epoch_length: u64,
    /// How many past epoch validator sets the consensus engine retains for
    /// resolving QCs whose `view` falls in a previous epoch (block sync,
    /// late Decide replay, etc.). Defaults to 32 (~32 minutes at
    /// epoch_length=30); raise this on networks with longer expected
    /// partitions. Clamped to `[1, 256]` by `validate()`.
    #[serde(default = "default_max_historical_epochs")]
    pub max_historical_epochs: usize,
}

/// Default for `ConsensusConfig::max_historical_epochs` when omitted from
/// JSON/TOML chainspecs (kept in sync with
/// `n42_consensus::DEFAULT_MAX_HISTORICAL_EPOCHS`).
pub(crate) fn default_max_historical_epochs() -> usize {
    32
}

/// Hard upper bound enforced by `ConsensusConfig::validate` (kept in sync with
/// `n42_consensus::MAX_HISTORICAL_EPOCHS_LIMIT`).
const MAX_HISTORICAL_EPOCHS_LIMIT: usize = 256;

/// Information about a validator in the initial set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ValidatorInfo {
    /// Validator's execution layer address (for rewards).
    pub address: Address,
    /// Validator's BLS public key (for consensus signing).
    pub bls_public_key: BlsPublicKey,
    /// Optional libp2p PeerId bound to this validator for direct P2P traffic.
    ///
    /// When configured, the node must present the matching libp2p private key
    /// via `N42_P2P_KEY`; deterministic index-derived PeerIds are no longer accepted
    /// for this validator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2p_peer_id: Option<String>,
}

impl ValidatorInfo {
    pub fn parsed_p2p_peer_id(&self) -> Result<Option<PeerId>, String> {
        self.p2p_peer_id
            .as_deref()
            .map(|peer_id| {
                PeerId::from_str(peer_id)
                    .map_err(|error| format!("invalid validator p2p_peer_id {peer_id}: {error}"))
            })
            .transpose()
    }
}

impl ConsensusConfig {
    /// Load consensus configuration from a TOML or JSON file.
    /// Format is determined by file extension (`.toml` or else JSON).
    /// The configuration is validated before returning.
    pub fn from_file(path: &std::path::Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        let config: Self = if path.extension().is_some_and(|ext| ext == "toml") {
            toml::from_str(&content)
                .map_err(|e| format!("TOML parse error in {}: {e}", path.display()))?
        } else {
            serde_json::from_str(&content)
                .map_err(|e| format!("JSON parse error in {}: {e}", path.display()))?
        };
        config.validate()?;
        Ok(config)
    }

    /// Create a default dev/test configuration (single validator, no preset keys).
    pub fn dev() -> Self {
        Self {
            slot_time_ms: 8000,
            validator_set_size: 1,
            fault_tolerance: 0,
            base_timeout_ms: 4000,
            max_timeout_ms: 8000,
            initial_validators: Vec::new(),
            epoch_length: 30,
            max_historical_epochs: default_max_historical_epochs(),
        }
    }

    /// Create a dev/test configuration with `count` deterministic validators.
    /// Keys are deterministic: validator `i` uses bytes `[0; 28] + (i+1).to_be_bytes()`.
    /// This matches `scripts/local-testnet.sh`.
    ///
    /// # Panics
    /// Panics if `count > 65535` (exceeds practical validator set limits).
    pub fn dev_multi(count: usize) -> Self {
        assert!(count <= 65535, "dev_multi: count {count} exceeds max 65535");
        let mut validators = Vec::with_capacity(count);
        for i in 0..count {
            let key_bytes = Self::deterministic_key_bytes(i);
            let sk = n42_primitives::BlsSecretKey::from_bytes(&key_bytes)
                .expect("deterministic BLS key should be valid");
            let pk = sk.public_key();
            // Use last 2 bytes for address to support up to 65535 validators.
            let mut addr_bytes = [0u8; 20];
            let val = (i + 1) as u16;
            addr_bytes[18..20].copy_from_slice(&val.to_be_bytes());
            validators.push(ValidatorInfo {
                address: Address::from(addr_bytes),
                bls_public_key: pk,
                p2p_peer_id: None,
            });
        }

        let f = if count >= 4 {
            ((count as u32) - 1) / 3
        } else {
            0
        };

        Self {
            slot_time_ms: 8000,
            validator_set_size: count as u32,
            fault_tolerance: f,
            base_timeout_ms: 20000,
            max_timeout_ms: 60000,
            initial_validators: validators,
            epoch_length: 30,
            max_historical_epochs: default_max_historical_epochs(),
        }
    }

    /// Generate deterministic 32-byte secret key material for validator at `index`.
    ///
    /// Matches `scripts/local-testnet.sh`: `printf '%056x%08x' 0 "$((index+1))"`.
    pub fn deterministic_key_bytes(index: usize) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        let val = (index + 1) as u32;
        bytes[28..32].copy_from_slice(&val.to_be_bytes());
        bytes
    }

    /// Returns the consensus quorum size (`n - f`) for the configured validator set.
    ///
    /// `n - f` is equal to `2f + 1` only when `n = 3f + 1`. Dynamic validator
    /// sets may have any valid size, so deriving quorum from `f` alone is unsafe.
    pub fn quorum_size(&self) -> u32 {
        self.validator_set_size.saturating_sub(self.fault_tolerance)
    }

    /// Validates that the configuration is internally consistent.
    ///
    /// Checks:
    /// - `validator_set_size >= 3f + 1` (Byzantine fault tolerance requirement)
    /// - `initial_validators.len()` matches `validator_set_size` (if validators are provided)
    /// - `base_timeout_ms <= max_timeout_ms`
    /// - `base_timeout_ms > 0` and `max_timeout_ms > 0`
    /// - `slot_time_ms > 0`
    /// - No duplicate validator addresses, BLS public keys, or configured p2p_peer_id values
    pub fn validate(&self) -> Result<(), String> {
        let min_validators = 3 * self.fault_tolerance + 1;
        if self.validator_set_size < min_validators {
            return Err(format!(
                "validator_set_size ({}) must be >= 3f+1 ({}) for fault_tolerance f={}",
                self.validator_set_size, min_validators, self.fault_tolerance
            ));
        }
        // If validators are provided, their count must match validator_set_size.
        if !self.initial_validators.is_empty()
            && self.initial_validators.len() as u32 != self.validator_set_size
        {
            return Err(format!(
                "initial_validators count ({}) does not match validator_set_size ({})",
                self.initial_validators.len(),
                self.validator_set_size
            ));
        }
        if self.base_timeout_ms > self.max_timeout_ms {
            return Err(format!(
                "base_timeout_ms ({}) must be <= max_timeout_ms ({})",
                self.base_timeout_ms, self.max_timeout_ms
            ));
        }
        if self.base_timeout_ms == 0 {
            return Err("base_timeout_ms must be > 0".to_string());
        }
        if self.max_timeout_ms == 0 {
            return Err("max_timeout_ms must be > 0".to_string());
        }
        if self.slot_time_ms == 0 {
            return Err("slot_time_ms must be > 0".to_string());
        }
        if self.max_historical_epochs == 0 {
            return Err("max_historical_epochs must be > 0".to_string());
        }
        if self.max_historical_epochs > MAX_HISTORICAL_EPOCHS_LIMIT {
            return Err(format!(
                "max_historical_epochs ({}) exceeds hard limit ({})",
                self.max_historical_epochs, MAX_HISTORICAL_EPOCHS_LIMIT
            ));
        }
        // Check for duplicate validator addresses.
        if !self.initial_validators.is_empty() {
            let mut seen_addrs = std::collections::HashSet::new();
            let mut seen_pks = std::collections::HashSet::new();
            let mut seen_peer_ids = std::collections::HashSet::new();
            let peer_id_presence = self
                .initial_validators
                .iter()
                .filter(|validator| validator.p2p_peer_id.is_some())
                .count();
            if peer_id_presence != 0 && peer_id_presence != self.initial_validators.len() {
                return Err(
                    "initial_validators must either all define p2p_peer_id or all omit it"
                        .to_string(),
                );
            }
            for v in &self.initial_validators {
                if !seen_addrs.insert(v.address) {
                    return Err(format!("duplicate validator address: {:?}", v.address));
                }
                if !seen_pks.insert(v.bls_public_key.to_bytes()) {
                    return Err("duplicate BLS public key in validator set".to_string());
                }
                if let Some(peer_id) = v.parsed_p2p_peer_id()?
                    && !seen_peer_ids.insert(peer_id)
                {
                    return Err(format!("duplicate validator p2p_peer_id: {peer_id}"));
                }
            }
        }
        Ok(())
    }

    /// Recommended `(slot_time_ms, base_timeout_ms, max_timeout_ms)` for a given network topology.
    ///
    /// Based on HotStuff-2 two-round protocol and real-world RTT measurements:
    /// - Quorum = n-f, only needs the (n-f)-th fastest validator to respond
    /// - Total consensus ≈ 2.5 × quorum_RTT (2 rounds + Decide broadcast)
    ///
    /// ```text
    /// Topology           quorum_RTT  consensus   recommended_slot  base_timeout
    /// ─────────────────  ──────────  ──────────  ────────────────  ────────────
    /// Local/single DC    <5ms        <15ms       1000ms            4000ms
    /// Same continent     30-80ms     100-200ms   1000ms            4000ms
    /// 3 continents       150-200ms   400-500ms   2000ms            8000ms
    /// Global (7 cont.)   250-300ms   650-750ms   3000ms            12000ms
    /// ```
    pub fn recommended_timing(topology: &str) -> (u64, u64, u64) {
        match topology {
            "local" => (1000, 4000, 8000),
            "regional" => (1000, 4000, 16000),
            "continental" => (2000, 8000, 30000),
            "global" => (3000, 12000, 60000),
            _ => (3000, 12000, 60000), // default to global (safest)
        }
    }
}

impl Default for ConsensusConfig {
    fn default() -> Self {
        Self::dev()
    }
}

/// N42 chain ID.
pub const N42_CHAIN_ID: u64 = 4242;

/// Returns the effective chain ID, allowing override via `N42_CHAIN_ID` environment variable.
///
/// This enables testnet/devnet deployments to use a different chain ID without recompiling.
/// The constant `N42_CHAIN_ID = 4242` is used as the default.
///
/// # Example
/// ```bash
/// N42_CHAIN_ID=1337 ./n42-node
/// ```
fn effective_chain_id() -> u64 {
    match std::env::var("N42_CHAIN_ID") {
        Ok(s) => match s.parse::<u64>() {
            Ok(id) => id,
            Err(_) => {
                eprintln!(
                    "WARNING: N42_CHAIN_ID env var '{}' is not a valid u64, using default {}",
                    s, N42_CHAIN_ID
                );
                N42_CHAIN_ID
            }
        },
        Err(_) => N42_CHAIN_ID,
    }
}

/// Create the N42 dev chain spec (reth ChainSpec) for testing.
/// This enables all Ethereum hardforks up through Cancun to get a modern EVM.
pub fn n42_dev_chainspec() -> Arc<ChainSpec> {
    let genesis = Genesis::default();

    let spec = ChainSpecBuilder::default()
        .chain(Chain::from_id(effective_chain_id()))
        .genesis(genesis)
        .cancun_activated()
        .build();

    Arc::new(spec)
}

/// 1e18 (1 N in wei) as a constant to avoid repeated `pow()` at runtime.
const WEI_PER_N: U256 = U256::from_limbs([1_000_000_000_000_000_000u64, 0, 0, 0]);

/// 10,000 N in wei.
fn ten_thousand_n() -> U256 {
    U256::from(10_000) * WEI_PER_N
}

/// Treasury address for initial token distribution.
/// Derived from a BIP-39 mnemonic via BIP-44 path m/44'/60'/0'/0/0.
/// The mnemonic and private key are stored securely outside the codebase.
pub const TREASURY_ADDRESS: Address = address!("8e182397c01d36E43c31e81BA52eE6480C80C8C2");

/// Pre-deployed stress-test storage burner contract address.
/// Used by `n42-stress --erc20-ratio` for mixed tx workloads.
pub const STRESS_CONTRACT_ADDRESS: Address = address!("000000000000000000000000000000000000C042");

/// Runtime bytecode for the stress-test storage burner contract.
/// On any call, it does:
///   1. `counters[caller]++` (SLOAD + SSTORE)
///   2. `values[caller] = timestamp` (SSTORE)
///
/// Gas cost: ~67.5k for a fresh caller — 21k intrinsic + 2×22.1k cold
/// `SSTORE_SET` + cold `SLOAD` + `KECCAK`. Callers MUST give a gas limit above
/// this (n42-stress uses 100k); a limit near the old ~45k estimate runs the call
/// out of gas, reverting both writes.
pub static STRESS_CONTRACT_BYTECODE: Bytes = bytes!(
    "33600052600060205260406000208054600101905560016020526040600020429055600160005260206000f3"
);

/// 3 billion N in wei (3,000,000,000 * 10^18).
fn three_billion_n() -> U256 {
    U256::from(3_000_000_000u64) * WEI_PER_N
}

/// Create a dev chain spec with pre-funded allocations.
///
/// Each validator address receives 10,000 N. Additionally, 10 test accounts
/// (addresses 0x10..0x19) each receive 10,000 N for transaction testing.
/// The treasury address receives 3 billion N for staker distribution and testing.
pub fn n42_dev_chainspec_with_alloc(validators: &[ValidatorInfo]) -> Arc<ChainSpec> {
    let mut alloc = std::collections::BTreeMap::new();
    let balance = ten_thousand_n();

    // Fund validator addresses.
    for v in validators {
        alloc.insert(
            v.address,
            GenesisAccount {
                balance,
                ..Default::default()
            },
        );
    }

    // Fund 10 test accounts (0x10..0x19).
    for i in 0..10u8 {
        let addr = Address::with_last_byte(0x10 + i);
        alloc.insert(
            addr,
            GenesisAccount {
                balance,
                ..Default::default()
            },
        );
    }

    // Fund treasury with 3 billion N for staker distribution.
    alloc.insert(
        TREASURY_ADDRESS,
        GenesisAccount {
            balance: three_billion_n(),
            ..Default::default()
        },
    );

    // Pre-deploy stress-test storage burner contract at a known address.
    // This contract does 2 SSTOREs per call (counter++ and timestamp write),
    // consuming ~45k gas — similar to an ERC-20 transfer.
    // Used by n42-stress --erc20-ratio for mixed tx workloads.
    alloc.insert(
        STRESS_CONTRACT_ADDRESS,
        GenesisAccount {
            balance: U256::ZERO,
            code: Some(STRESS_CONTRACT_BYTECODE.clone()),
            ..Default::default()
        },
    );

    let genesis = Genesis {
        alloc,
        ..Default::default()
    };
    Arc::new(
        ChainSpecBuilder::default()
            .chain(Chain::from_id(effective_chain_id()))
            .genesis(genesis)
            .cancun_activated()
            .build(),
    )
}

/// Load a chain spec from a genesis JSON file (production use).
///
/// The file should contain a standard Ethereum-style genesis JSON with
/// `alloc`, `config`, etc. fields. A Profile-1 genesis (`config.n42Profile`)
/// goes through the Profile-1 reader and the AM39 start check instead.
pub fn n42_chainspec_from_genesis(genesis_path: &Path) -> Result<Arc<ChainSpec>, String> {
    let content = std::fs::read_to_string(genesis_path)
        .map_err(|e| format!("read genesis {}: {e}", genesis_path.display()))?;
    if let Ok(raw) = serde_json::from_str::<serde_json::Value>(&content)
        && profile1::raw_genesis_declares_profile(&raw)
    {
        let (spec, _, _) = profile1::profile1_chain_spec_from_text(&content)
            .map_err(|e| format!("genesis {}: {e}", genesis_path.display()))?;
        profile1::check_profile1_start_genesis(&spec.genesis)
            .map_err(|e| format!("genesis {}: {e}", genesis_path.display()))?;
        return Ok(Arc::new(spec));
    }
    let genesis: Genesis = serde_json::from_str(&content)
        .map_err(|e| format!("parse genesis {}: {e}", genesis_path.display()))?;
    native::pq_tx_block(&genesis)
        .map_err(|e| format!("genesis {}: {e}", genesis_path.display()))?;
    Ok(Arc::new(
        ChainSpecBuilder::default()
            .chain(Chain::from_id(effective_chain_id()))
            .genesis(genesis)
            .cancun_activated()
            .build(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock, PoisonError};
    use tempfile::TempDir;

    fn chain_id_env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn with_chain_id_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = chain_id_env_lock()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = std::env::var("N42_CHAIN_ID").ok();
        match value {
            Some(value) => unsafe { std::env::set_var("N42_CHAIN_ID", value) },
            None => unsafe { std::env::remove_var("N42_CHAIN_ID") },
        }

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));

        match previous {
            Some(value) => unsafe { std::env::set_var("N42_CHAIN_ID", value) },
            None => unsafe { std::env::remove_var("N42_CHAIN_ID") },
        }

        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn temp_path(filename: &str) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
        (dir, path)
    }

    #[test]
    fn test_consensus_config_dev() {
        let config = ConsensusConfig::dev();

        assert_eq!(config.slot_time_ms, 8000, "dev slot time should be 8000ms");
        assert_eq!(
            config.validator_set_size, 1,
            "dev validator set size should be 1"
        );
        assert_eq!(config.fault_tolerance, 0, "dev fault tolerance should be 0");
        assert_eq!(
            config.base_timeout_ms, 4000,
            "dev base timeout should be 4000ms"
        );
        assert_eq!(
            config.max_timeout_ms, 8000,
            "dev max timeout should be 8000ms"
        );
        assert!(
            config.initial_validators.is_empty(),
            "dev initial_validators should be empty"
        );
    }

    #[test]
    fn test_consensus_config_quorum_size() {
        let test_cases = [(4, 1, 3), (5, 1, 4), (7, 2, 5), (10, 3, 7), (21, 6, 15)];

        for (n, expected_f, expected_quorum) in test_cases {
            let config = ConsensusConfig::dev_multi(n);
            assert_eq!(config.fault_tolerance, expected_f, "f for n={n}");
            assert_eq!(
                config.quorum_size(),
                expected_quorum,
                "n-f quorum for n={n}"
            );
        }
    }

    #[test]
    fn test_n42_dev_chainspec() {
        with_chain_id_env(None, || {
            let spec = n42_dev_chainspec();
            assert_eq!(
                spec.chain().id(),
                4242,
                "n42 dev chain spec should have chain_id 4242"
            );
        });
    }

    #[test]
    fn test_consensus_config_validate() {
        // Dev config should be valid
        let dev = ConsensusConfig::dev();
        assert!(dev.validate().is_ok(), "dev config should be valid");

        // Invalid: fault_tolerance too high for validator_set_size
        let mut bad = ConsensusConfig::dev();
        bad.validator_set_size = 3;
        bad.fault_tolerance = 1; // needs 3*1+1=4 validators, only have 3
        assert!(
            bad.validate().is_err(),
            "should reject f=1 with only 3 validators"
        );

        // Valid: 4 validators, f=1
        bad.validator_set_size = 4;
        assert!(
            bad.validate().is_ok(),
            "should accept f=1 with 4 validators"
        );

        // Invalid: base_timeout > max_timeout
        let mut bad_timeout = ConsensusConfig::dev();
        bad_timeout.base_timeout_ms = 10000;
        bad_timeout.max_timeout_ms = 5000;
        assert!(
            bad_timeout.validate().is_err(),
            "should reject base > max timeout"
        );

        // Invalid: slot_time_ms = 0
        let mut bad_slot = ConsensusConfig::dev();
        bad_slot.slot_time_ms = 0;
        assert!(bad_slot.validate().is_err(), "should reject zero slot time");
    }

    #[test]
    fn test_consensus_config_dev_multi() {
        let config = ConsensusConfig::dev_multi(3);
        assert_eq!(config.validator_set_size, 3);
        assert_eq!(config.fault_tolerance, 0); // 3 < 4, so f=0
        assert_eq!(config.initial_validators.len(), 3);

        // Keys should be deterministic and distinct.
        let pk0 = config.initial_validators[0].bls_public_key.to_bytes();
        let pk1 = config.initial_validators[1].bls_public_key.to_bytes();
        let pk2 = config.initial_validators[2].bls_public_key.to_bytes();
        assert_ne!(pk0, pk1);
        assert_ne!(pk1, pk2);

        // Addresses should match pattern.
        assert_eq!(
            config.initial_validators[0].address,
            Address::with_last_byte(1)
        );
        assert_eq!(
            config.initial_validators[1].address,
            Address::with_last_byte(2)
        );
    }

    #[test]
    fn test_consensus_config_dev_multi_4() {
        let config = ConsensusConfig::dev_multi(4);
        assert_eq!(config.fault_tolerance, 1); // (4-1)/3 = 1
        assert_eq!(config.quorum_size(), 3); // n-f = 4-1 = 3
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_deterministic_key_bytes() {
        let k0 = ConsensusConfig::deterministic_key_bytes(0);
        assert_eq!(k0[31], 1);
        assert_eq!(k0[30], 0);

        let k1 = ConsensusConfig::deterministic_key_bytes(1);
        assert_eq!(k1[31], 2);

        // Verify roundtrip: key bytes → secret key → public key → sign/verify.
        use n42_primitives::BlsSecretKey;
        let sk = BlsSecretKey::from_bytes(&k0).unwrap();
        let pk = sk.public_key();
        let sig = sk.sign(b"test");
        pk.verify(b"test", &sig).unwrap();
    }

    #[test]
    fn test_consensus_config_from_json_file() {
        use std::io::Write;

        let config = ConsensusConfig::dev_multi(4);
        let json = serde_json::to_string_pretty(&config).unwrap();

        let (_dir, path) = temp_path("test_config.json");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(json.as_bytes()).unwrap();

        let loaded = ConsensusConfig::from_file(&path).expect("should load JSON config");
        assert_eq!(loaded.validator_set_size, 4);
        assert_eq!(loaded.fault_tolerance, 1);
        assert_eq!(loaded.initial_validators.len(), 4);
        assert!(loaded.validate().is_ok());
    }

    #[test]
    fn test_consensus_config_from_toml_file() {
        use std::io::Write;

        let toml_content = r#"
slot_time_ms = 8000
validator_set_size = 1
fault_tolerance = 0
base_timeout_ms = 4000
max_timeout_ms = 8000
initial_validators = []
epoch_length = 0
"#;
        let (_dir, path) = temp_path("test_config.toml");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(toml_content.as_bytes()).unwrap();

        let loaded = ConsensusConfig::from_file(&path).expect("should load TOML config");
        assert_eq!(loaded.slot_time_ms, 8000);
        assert_eq!(loaded.validator_set_size, 1);
        assert!(loaded.validate().is_ok());
    }

    #[test]
    fn test_consensus_config_from_file_nonexistent() {
        let result = ConsensusConfig::from_file(std::path::Path::new("/nonexistent/path.json"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("failed to read config"));
    }

    #[test]
    fn test_consensus_config_from_file_invalid_json() {
        use std::io::Write;

        let (_dir, path) = temp_path("bad_config.json");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"not valid json {{{").unwrap();

        let result = ConsensusConfig::from_file(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("JSON parse error"));
    }

    #[test]
    fn test_consensus_config_from_file_validation_fails() {
        use std::io::Write;

        // Create a config where slot_time_ms = 0 (invalid)
        let json = r#"{
            "slot_time_ms": 0,
            "validator_set_size": 1,
            "fault_tolerance": 0,
            "base_timeout_ms": 4000,
            "max_timeout_ms": 8000,
            "initial_validators": []
        }"#;
        let (_dir, path) = temp_path("invalid_config.json");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(json.as_bytes()).unwrap();

        let result = ConsensusConfig::from_file(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("slot_time_ms"));
    }

    #[test]
    fn test_dev_chainspec_with_alloc() {
        with_chain_id_env(None, || {
            let config = ConsensusConfig::dev_multi(3);
            let spec = n42_dev_chainspec_with_alloc(&config.initial_validators);
            assert_eq!(spec.chain().id(), N42_CHAIN_ID);

            let genesis = &spec.genesis;
            // Validator addresses should be funded.
            for v in &config.initial_validators {
                let account = genesis
                    .alloc
                    .get(&v.address)
                    .expect("validator should have allocation");
                assert!(
                    account.balance > U256::ZERO,
                    "validator balance should be non-zero"
                );
            }
            // Test accounts should be funded.
            for i in 0..10u8 {
                let addr = Address::with_last_byte(0x10 + i);
                let account = genesis
                    .alloc
                    .get(&addr)
                    .expect("test account should have allocation");
                assert_eq!(account.balance, ten_thousand_n());
            }
        });
    }

    #[test]
    fn test_dev_chainspec_with_alloc_empty_validators() {
        with_chain_id_env(None, || {
            let spec = n42_dev_chainspec_with_alloc(&[]);
            // Empty validator set still pre-funds the 10 test accounts, treasury,
            // and the predeployed stress contract used by LAN pressure tests.
            assert_eq!(spec.genesis.alloc.len(), 12);
            assert!(spec.genesis.alloc.contains_key(&TREASURY_ADDRESS));
            let contract = spec
                .genesis
                .alloc
                .get(&STRESS_CONTRACT_ADDRESS)
                .expect("stress contract should be predeployed");
            assert_eq!(
                contract.code.as_ref(),
                Some(&STRESS_CONTRACT_BYTECODE),
                "stress contract bytecode should be present in genesis alloc"
            );
        });
    }

    #[test]
    fn test_chainspec_from_genesis_file() {
        use std::io::Write;

        let genesis_json = r#"{
            "alloc": {
                "0x0000000000000000000000000000000000000001": {
                    "balance": "0xDE0B6B3A7640000"
                }
            }
        }"#;

        let (_dir, path) = temp_path("genesis.json");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(genesis_json.as_bytes()).unwrap();

        with_chain_id_env(None, || {
            let spec = n42_chainspec_from_genesis(&path).expect("should load genesis");
            assert_eq!(spec.chain().id(), N42_CHAIN_ID);
            assert!(!spec.genesis.alloc.is_empty());
        });
    }

    #[test]
    fn test_chainspec_from_genesis_nonexistent() {
        let result = n42_chainspec_from_genesis(std::path::Path::new("/nonexistent/genesis.json"));
        assert!(result.is_err());
    }

    #[test]
    fn test_consensus_config_default() {
        let default_config = ConsensusConfig::default();
        let dev_config = ConsensusConfig::dev();

        assert_eq!(default_config.slot_time_ms, dev_config.slot_time_ms);
        assert_eq!(
            default_config.validator_set_size,
            dev_config.validator_set_size
        );
        assert_eq!(default_config.fault_tolerance, dev_config.fault_tolerance);
        assert_eq!(default_config.base_timeout_ms, dev_config.base_timeout_ms);
        assert_eq!(default_config.max_timeout_ms, dev_config.max_timeout_ms);
        assert_eq!(
            default_config.initial_validators.len(),
            dev_config.initial_validators.len(),
            "Default and dev should have the same (empty) validator set"
        );
    }

    #[test]
    fn test_from_file_invalid_toml() {
        use std::io::Write;

        let (_dir, path) = temp_path("bad_config.toml");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"not = [valid toml {{{{").unwrap();

        let result = ConsensusConfig::from_file(&path);
        assert!(result.is_err(), "invalid TOML should fail");
        assert!(
            result.unwrap_err().contains("TOML parse error"),
            "error should mention TOML parse error"
        );
    }

    #[test]
    fn test_dev_multi_zero_requires_validation() {
        let config = ConsensusConfig::dev_multi(0);
        assert_eq!(config.validator_set_size, 0);
        assert!(config.initial_validators.is_empty());
        // validator_set_size=0 < 3*0+1=1 → validation fails
        let result = config.validate();
        assert!(result.is_err(), "dev_multi(0) should fail validation");
    }

    #[test]
    fn test_epoch_length_serde_default() {
        // JSON without epoch_length field should deserialize with epoch_length=0
        let json = r#"{
            "slot_time_ms": 8000,
            "validator_set_size": 1,
            "fault_tolerance": 0,
            "base_timeout_ms": 4000,
            "max_timeout_ms": 8000,
            "initial_validators": []
        }"#;
        let config: ConsensusConfig =
            serde_json::from_str(json).expect("should deserialize without epoch_length field");
        assert_eq!(config.epoch_length, 0, "epoch_length should default to 0");
    }

    #[test]
    fn test_dev_multi_deterministic_keys() {
        // Two calls with same count should produce identical keys
        let c1 = ConsensusConfig::dev_multi(4);
        let c2 = ConsensusConfig::dev_multi(4);
        for i in 0..4 {
            assert_eq!(
                c1.initial_validators[i].bls_public_key.to_bytes(),
                c2.initial_validators[i].bls_public_key.to_bytes(),
                "validator {} public key should be deterministic",
                i
            );
            assert_eq!(
                c1.initial_validators[i].address, c2.initial_validators[i].address,
                "validator {} address should be deterministic",
                i
            );
        }
    }

    #[test]
    fn test_validate_equal_timeouts() {
        // base_timeout == max_timeout should be valid (edge of <= check)
        let mut config = ConsensusConfig::dev();
        config.base_timeout_ms = 5000;
        config.max_timeout_ms = 5000;
        assert!(
            config.validate().is_ok(),
            "base == max timeout should be valid"
        );
    }

    #[test]
    fn test_validate_max_historical_epochs_bounds() {
        let mut cfg = ConsensusConfig::dev();
        cfg.max_historical_epochs = 0;
        assert!(
            cfg.validate()
                .unwrap_err()
                .contains("max_historical_epochs")
        );

        cfg.max_historical_epochs = MAX_HISTORICAL_EPOCHS_LIMIT + 1;
        assert!(cfg.validate().unwrap_err().contains("exceeds hard limit"));

        cfg.max_historical_epochs = 1;
        assert!(cfg.validate().is_ok());
        cfg.max_historical_epochs = MAX_HISTORICAL_EPOCHS_LIMIT;
        assert!(cfg.validate().is_ok());
        cfg.max_historical_epochs = 32;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_default_max_historical_epochs_when_omitted_in_json() {
        // Old chainspec without max_historical_epochs must deserialize via #[serde(default)].
        let json = r#"{
            "slot_time_ms": 2000,
            "validator_set_size": 4,
            "fault_tolerance": 1,
            "base_timeout_ms": 4000,
            "max_timeout_ms": 8000,
            "initial_validators": [],
            "epoch_length": 30
        }"#;
        let cfg: ConsensusConfig = serde_json::from_str(json).expect("must deserialize");
        assert_eq!(cfg.max_historical_epochs, default_max_historical_epochs());
    }

    #[test]
    fn test_validate_rejects_partial_p2p_peer_id_configuration() {
        let mut config = ConsensusConfig::dev_multi(4);
        config.initial_validators[0].p2p_peer_id = Some(PeerId::random().to_string());

        let error = config.validate().unwrap_err();
        assert!(error.contains("all define p2p_peer_id or all omit it"));
    }

    #[test]
    fn test_validate_rejects_duplicate_p2p_peer_id() {
        let mut config = ConsensusConfig::dev_multi(4);
        let peer_id = PeerId::random().to_string();
        for validator in &mut config.initial_validators {
            validator.p2p_peer_id = Some(peer_id.clone());
        }

        let error = config.validate().unwrap_err();
        assert!(error.contains("duplicate validator p2p_peer_id"));
    }

    #[test]
    fn test_validate_rejects_invalid_p2p_peer_id() {
        let mut config = ConsensusConfig::dev_multi(4);
        for validator in &mut config.initial_validators {
            validator.p2p_peer_id = Some("not-a-peer-id".to_string());
        }

        let error = config.validate().unwrap_err();
        assert!(error.contains("invalid validator p2p_peer_id"));
    }

    #[test]
    fn test_dev_multi_7_and_10_validators() {
        // n=7: f=(7-1)/3=2, quorum=n-f=5, need 3*2+1=7 ≤ 7 → valid
        let c7 = ConsensusConfig::dev_multi(7);
        assert_eq!(c7.fault_tolerance, 2);
        assert_eq!(c7.quorum_size(), 5);
        assert_eq!(c7.initial_validators.len(), 7);
        assert!(c7.validate().is_ok(), "7-validator config should be valid");

        // n=10: f=(10-1)/3=3, quorum=n-f=7, need 3*3+1=10 ≤ 10 → valid
        let c10 = ConsensusConfig::dev_multi(10);
        assert_eq!(c10.fault_tolerance, 3);
        assert_eq!(c10.quorum_size(), 7);
        assert_eq!(c10.initial_validators.len(), 10);
        assert!(
            c10.validate().is_ok(),
            "10-validator config should be valid"
        );
    }

    #[test]
    fn test_chain_id_default() {
        with_chain_id_env(None, || {
            assert_eq!(effective_chain_id(), N42_CHAIN_ID);
        });
    }

    #[test]
    fn test_chain_id_env_override() {
        with_chain_id_env(Some("1337"), || {
            let id = effective_chain_id();
            assert_eq!(
                id, 1337,
                "N42_CHAIN_ID env var should override the default chain ID"
            );
        });
    }

    #[test]
    fn test_chain_id_invalid_override_falls_back_to_default() {
        with_chain_id_env(Some("not-a-number"), || {
            assert_eq!(effective_chain_id(), N42_CHAIN_ID);
        });
    }

    /// AM39 built-in specs: n42-26 embeds no Profile-1 spec. The specs built
    /// in code are not Profile 1 (no `n42Profile`), so the raw-text rule has
    /// nothing to scan; a Profile-1 spec added here must ship as JSON text.
    #[test]
    fn built_in_specs_are_not_profile1() {
        let validators = ConsensusConfig::dev_multi(4).initial_validators;
        for spec in [
            n42_dev_chainspec(),
            n42_dev_chainspec_with_alloc(&validators),
        ] {
            assert!(!profile1::genesis_declares_profile(&spec.genesis));
        }
    }
}
