//! Standard amendment AM39: the Profile-1 consensus configuration is bound
//! into the genesis hash.
//!
//! - [`profile1_config_digest`]: `configDigest = keccak256("N42P1CFG" ‖ 0x01 ‖
//!   fields)` over the AM39 field table, computed from the raw genesis
//!   `config` with no default applied (every field explicit);
//! - [`check_profile1_extra_data`]: genesis `extraData` is exactly the 32-byte
//!   digest;
//! - [`check_profile1_genesis_text`] / [`check_profile1_genesis_value`]: the
//!   AM39 integer and key rules that bind the pre-image to the file's bytes:
//!   a key repeated within one object, a key that differs only in case from a
//!   key the specification names, two alloc keys naming one address or two
//!   storage keys naming one slot (rule 3a), and a JSON number literal above
//!   2^53-1 (rule 2) refuse the genesis;
//! - [`am39_uint`]: the canonical integer forms (rule 1) and field widths.

use super::Profile1GenesisError as Error;
use alloy_primitives::{B256, U256, keccak256};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// The ASCII magic that starts the configDigest pre-image.
pub const PROFILE1_CONFIG_DIGEST_MAGIC: &[u8; 8] = b"N42P1CFG";
/// The only configDigest encoding version this client implements.
pub const PROFILE1_CONFIG_DIGEST_VERSION: u8 = 1;

/// The encoding version of a config with `pqTxBlock`, whose height follows at
/// the very end as 8 big-endian bytes.
pub const PROFILE1_CONFIG_DIGEST_VERSION_PQ: u8 = 2;
/// The largest JSON number literal a Profile-1 genesis may hold (rule 2);
/// larger values must be strings.
pub const PROFILE1_MAX_JSON_NUMBER: u64 = (1 << 53) - 1;

/// The AM39 field table, in encoding order.
const FORK_BLOCKS: [&str; 11] = [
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
];
const FORK_TIMES: [&str; 5] = [
    "shanghaiTime",
    "cancunTime",
    "pragueTime",
    "osakaTime",
    "amsterdamTime",
];
const BLOB_FORKS: [&str; 3] = ["cancun", "prague", "osaka"];
const BLOB_KEYS: [&str; 3] = ["target", "max", "baseFeeUpdateFraction"];
const HOTSTUFF_UINTS: [&str; 8] = [
    "leaderTenure",
    "baseTimeoutMs",
    "maxTimeoutMs",
    "blockIntervalMs",
    "epochLength",
    "deferredExecutionDepth",
    "gasLimit",
    "maxBlockBytes",
];
const POOL_UINTS: [&str; 3] = ["poolSize", "committeeSize", "rampBlocks"];

/// Top-level genesis keys a Profile-1 file or this client's genesis reader
/// names (for the case-variant rule).
const GENESIS_TOP_KEYS: &[&str] = &[
    "alloc",
    "baseFeePerGas",
    "blobGasUsed",
    "coinbase",
    "config",
    "difficulty",
    "excessBlobGas",
    "extraData",
    "gasLimit",
    "gasUsed",
    "hash",
    "miners",
    "mixHash",
    "nonce",
    "number",
    "parentHash",
    "receiptTrie",
    "slotNumber",
    "stateRoot",
    "timestamp",
    "transactionsTrie",
];
/// Keys of one alloc account.
const ACCOUNT_KEYS: &[&str] = &["balance", "code", "nonce", "secretKey", "storage"];

/// A non-negative integer of at most `bits` bits in an AM39 canonical form:
/// a JSON number literal up to 2^53-1, a decimal string ("0" or digits with
/// no leading zero) or a hex string (lowercase "0x", at least one digit, no
/// leading zero, the digits in any case).
pub fn am39_uint(value: &Value, bits: usize) -> Result<U256, String> {
    let number = match value {
        Value::Number(number) => {
            let n = number
                .as_u64()
                .ok_or_else(|| format!("{number} is not a non-negative integer (AM39)"))?;
            if n > PROFILE1_MAX_JSON_NUMBER {
                return Err(format!(
                    "JSON number {n} exceeds 2^53-1; write it as a string (AM39)"
                ));
            }
            U256::from(n)
        }
        Value::String(text) => parse_canonical_uint_str(text).ok_or_else(|| {
            format!(
                "string integer {text:?} is not canonical: decimal \"0\" or digits without a leading zero, or lowercase 0x hex without a leading zero (AM39)"
            )
        })?,
        other => return Err(format!("{other} is not an integer")),
    };
    if number.bit_len() > bits {
        return Err(format!("{value} does not fit {bits} bits"));
    }
    Ok(number)
}

/// Rule 1 for one string; `None` when it is not canonical or exceeds 256
/// bits.
pub fn parse_canonical_uint_str(text: &str) -> Option<U256> {
    let (digits, radix) = match text.strip_prefix("0x") {
        Some(hex) => (hex, 16),
        None => (text, 10),
    };
    let canonical = !digits.is_empty()
        && digits.bytes().all(|byte| match radix {
            16 => byte.is_ascii_hexdigit(),
            _ => byte.is_ascii_digit(),
        })
        && (digits == "0" || !digits.starts_with('0'));
    canonical
        .then(|| U256::from_str_radix(digits, radix).ok())
        .flatten()
}

/// Whether `obj` holds `key` with a non-null value.
fn present(obj: &Map<String, Value>, key: &str) -> bool {
    obj.get(key).is_some_and(|value| !value.is_null())
}

fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, Error> {
    value
        .as_object()
        .ok_or_else(|| Error(format!("{path} is not an object")))
}

/// The configDigest pre-image writer over a raw `config`.
struct Encoder {
    out: Vec<u8>,
}

impl Encoder {
    fn uint(
        &mut self,
        obj: &Map<String, Value>,
        path: &str,
        key: &str,
        bytes: usize,
    ) -> Result<(), Error> {
        let value = am39_uint(&obj[key], bytes * 8)
            .map_err(|error| Error(format!("{path}.{key}: {error}")))?;
        self.out
            .extend_from_slice(&value.to_be_bytes::<32>()[32 - bytes..]);
        Ok(())
    }

    fn text(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Result<(), Error> {
        let text = obj[key]
            .as_str()
            .ok_or_else(|| Error(format!("{path}.{key} must be a string")))?;
        if text.len() > 255 || !text.is_ascii() {
            return Err(Error(format!(
                "{path}.{key} must be ASCII of at most 255 bytes"
            )));
        }
        self.out.push(text.len() as u8);
        self.out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn fixed(
        &mut self,
        obj: &Map<String, Value>,
        path: &str,
        key: &str,
        len: usize,
    ) -> Result<(), Error> {
        let text = obj[key]
            .as_str()
            .ok_or_else(|| Error(format!("{path}.{key} must be a hex string")))?;
        let bytes = alloy_primitives::hex::decode(text.strip_prefix("0x").unwrap_or(text))
            .ok()
            .filter(|bytes| bytes.len() == len)
            .ok_or_else(|| Error(format!("{path}.{key}: {text:?} is not {len} bytes of hex")))?;
        self.out.extend_from_slice(&bytes);
        Ok(())
    }
}

/// AM39 configDigest (version 1; 2 with `pqTxBlock`) of a raw genesis `config` object, and its
/// pre-image. Every field of the table must be present explicitly (an
/// omitted or null field refuses the config before anything is encoded);
/// `blobSchedule` holds exactly `cancun`, `prague` and `osaka`.
pub fn profile1_config_digest(config: &Map<String, Value>) -> Result<(B256, Vec<u8>), Error> {
    let mut missing = Vec::new();
    let config_keys = ["chainId", "n42Profile"]
        .into_iter()
        .chain(FORK_BLOCKS)
        .chain(["terminalTotalDifficulty", "terminalTotalDifficultyPassed"])
        .chain(FORK_TIMES)
        .chain(["blobSchedule", "consensus", "stateScheme", "hotstuff"]);
    missing.extend(
        config_keys
            .filter(|key| !present(config, key))
            .map(str::to_owned),
    );

    let hotstuff = match config.get("hotstuff").filter(|value| !value.is_null()) {
        Some(value) => Some(object(value, "config.hotstuff")?),
        None => None,
    };
    let mut pool = None;
    if let Some(hotstuff) = hotstuff {
        let hotstuff_keys = ["validators"].into_iter().chain(HOTSTUFF_UINTS).chain([
            "committeePool",
            "devBlockReward",
            "devFaucetAddress",
        ]);
        missing.extend(
            hotstuff_keys
                .filter(|key| !present(hotstuff, key))
                .map(|key| format!("hotstuff.{key}")),
        );
        if present(hotstuff, "committeePool") {
            let committee_pool =
                object(&hotstuff["committeePool"], "config.hotstuff.committeePool")?;
            missing.extend(
                ["seedHex"]
                    .into_iter()
                    .chain(POOL_UINTS)
                    .filter(|key| !present(committee_pool, key))
                    .map(|key| format!("hotstuff.committeePool.{key}")),
            );
            pool = Some(committee_pool);
        }
    }
    let mut blobs = Vec::new();
    if present(config, "blobSchedule") {
        let schedule = object(&config["blobSchedule"], "config.blobSchedule")?;
        if let Some(key) = schedule
            .keys()
            .find(|key| !BLOB_FORKS.contains(&key.as_str()))
        {
            return Err(Error(format!(
                "config.blobSchedule: key {key:?} refused: exactly {} (AM39)",
                BLOB_FORKS.join(", ")
            )));
        }
        for fork in BLOB_FORKS {
            if !present(schedule, fork) {
                missing.push(format!("blobSchedule.{fork}"));
                continue;
            }
            let entry = object(&schedule[fork], &format!("config.blobSchedule.{fork}"))?;
            missing.extend(
                BLOB_KEYS
                    .into_iter()
                    .filter(|key| !present(entry, key))
                    .map(|key| format!("blobSchedule.{fork}.{key}")),
            );
            blobs.push((fork, entry));
        }
    }
    if !missing.is_empty() {
        return Err(Error(format!(
            "refused: missing {} (AM39: every config field is explicit)",
            missing.join(", ")
        )));
    }
    let (Some(hotstuff), Some(pool)) = (hotstuff, pool) else {
        return Err(Error(
            "refused: missing hotstuff.committeePool (AM39)".to_owned(),
        ));
    };

    let mut enc = Encoder {
        out: Vec::with_capacity(1024),
    };
    enc.out.extend_from_slice(PROFILE1_CONFIG_DIGEST_MAGIC);
    let pq_tx_block = config.get(crate::native::PQ_TX_BLOCK_KEY);
    enc.out.push(if pq_tx_block.is_some() {
        PROFILE1_CONFIG_DIGEST_VERSION_PQ
    } else {
        PROFILE1_CONFIG_DIGEST_VERSION
    });
    enc.uint(config, "config", "chainId", 8)?;
    enc.uint(config, "config", "n42Profile", 1)?;
    for key in FORK_BLOCKS {
        enc.uint(config, "config", key, 8)?;
    }
    enc.uint(config, "config", "terminalTotalDifficulty", 32)?;
    match &config["terminalTotalDifficultyPassed"] {
        Value::Bool(passed) => enc.out.push(u8::from(*passed)),
        other => {
            return Err(Error(format!(
                "config.terminalTotalDifficultyPassed must be a JSON bool, got {other}"
            )));
        }
    }
    for key in FORK_TIMES {
        enc.uint(config, "config", key, 8)?;
    }
    for (fork, entry) in blobs {
        let path = format!("config.blobSchedule.{fork}");
        for key in BLOB_KEYS {
            enc.uint(entry, &path, key, 8)?;
        }
    }
    enc.text(config, "config", "consensus")?;
    enc.text(config, "config", "stateScheme")?;

    let path = "config.hotstuff";
    let validators = hotstuff["validators"]
        .as_array()
        .ok_or_else(|| Error(format!("{path}.validators must be an array")))?;
    let count = u16::try_from(validators.len()).map_err(|_| {
        Error(format!(
            "{path}.validators: {} entries exceed a u16 count",
            validators.len()
        ))
    })?;
    enc.out.extend_from_slice(&count.to_be_bytes());
    for (index, validator) in validators.iter().enumerate() {
        let path = format!("{path}.validators[{index}]");
        let validator = object(validator, &path)?;
        if let Some(key) = ["address", "blsKey"]
            .into_iter()
            .find(|key| !present(validator, key))
        {
            return Err(Error(format!(
                "refused: missing {}.{key} (AM39: every config field is explicit)",
                path.trim_start_matches("config.")
            )));
        }
        enc.fixed(validator, &path, "address", 20)?;
        enc.fixed(validator, &path, "blsKey", 48)?;
    }
    for key in HOTSTUFF_UINTS {
        enc.uint(hotstuff, path, key, 8)?;
    }
    let pool_path = "config.hotstuff.committeePool";
    enc.fixed(pool, pool_path, "seedHex", 32)?;
    for key in POOL_UINTS {
        enc.uint(pool, pool_path, key, 8)?;
    }
    enc.uint(hotstuff, path, "devBlockReward", 32)?;
    enc.fixed(hotstuff, path, "devFaucetAddress", 20)?;
    if let Some(height) = pq_tx_block {
        let height = crate::native::pq_tx_height(height).map_err(Error)?;
        enc.out.extend_from_slice(&height.to_be_bytes());
    }
    Ok((keccak256(&enc.out), enc.out))
}

/// AM39: genesis `extraData` must be exactly the 32-byte configDigest; empty,
/// another length or another value refuses the start.
pub fn check_profile1_extra_data(extra: &[u8], digest: B256) -> Result<(), Error> {
    if extra.len() != B256::len_bytes() {
        return Err(Error(format!(
            "genesis extraData must be the 32-byte configDigest {digest} (AM39), got {} bytes",
            extra.len()
        )));
    }
    if extra != digest.as_slice() {
        return Err(Error(format!(
            "genesis extraData 0x{} is not the configDigest {digest} of this config (AM39)",
            alloy_primitives::hex::encode(extra)
        )));
    }
    Ok(())
}

/// AM39 rules 2, 3 and 3a over the genesis file as written, before any
/// decoding: a key repeated within one object anywhere in the file, a key
/// that differs only in case from a key the specification names, two alloc
/// keys naming the same address, two storage keys of one account naming the
/// same slot, and a JSON number literal above 2^53-1 refuse the genesis
/// (refused, never normalised). Trailing data after the object refuses it too.
pub fn check_profile1_genesis_text(text: &str) -> Result<(), Error> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    Scan {
        node: Node::Top,
        path: "genesis",
    }
    .deserialize(&mut deserializer)
    .and_then(|()| deserializer.end())
    .map_err(|error| Error(error.to_string()))
}

/// [`check_profile1_genesis_text`] over an already parsed value. A key
/// repeated verbatim within one object cannot be seen here (the parser kept
/// one); every other rule applies.
pub fn check_profile1_genesis_value(raw: &Value) -> Result<(), Error> {
    Scan {
        node: Node::Top,
        path: "genesis",
    }
    .deserialize(raw)
    .map_err(|error| Error(error.to_string()))
}

/// Where in the genesis an object or value sits, for the key rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Node {
    Top,
    Config,
    Hotstuff,
    CommitteePool,
    Validators,
    Validator,
    BlobSchedule,
    BlobEntry,
    Alloc,
    Account,
    Storage,
    Other,
}

impl Node {
    /// The key names the specification gives this object, for the
    /// case-variant rule; empty where keys are data.
    fn spec_keys(self) -> Vec<&'static str> {
        match self {
            Self::Top => GENESIS_TOP_KEYS.to_vec(),
            Self::Config => super::config::CONFIG_MANDATORY_KEYS
                .iter()
                .chain(super::config::CONFIG_OPTIONAL_KEYS)
                .copied()
                .collect(),
            Self::Hotstuff => super::config::HOTSTUFF_KEYS.to_vec(),
            Self::CommitteePool => super::config::COMMITTEE_POOL_KEYS.to_vec(),
            Self::Validator => super::config::VALIDATOR_KEYS.to_vec(),
            Self::BlobSchedule => BLOB_FORKS.to_vec(),
            Self::BlobEntry => BLOB_KEYS.to_vec(),
            Self::Account => ACCOUNT_KEYS.to_vec(),
            Self::Validators | Self::Alloc | Self::Storage | Self::Other => Vec::new(),
        }
    }

    /// The node of the value under `key` in this object.
    fn child(self, key: &str) -> Self {
        match (self, key) {
            (Self::Top, "config") => Self::Config,
            (Self::Top, "alloc") => Self::Alloc,
            (Self::Config, "hotstuff") => Self::Hotstuff,
            (Self::Config, "blobSchedule") => Self::BlobSchedule,
            (Self::BlobSchedule, _) => Self::BlobEntry,
            (Self::Hotstuff, "committeePool") => Self::CommitteePool,
            (Self::Hotstuff, "validators") => Self::Validators,
            (Self::Alloc, _) => Self::Account,
            (Self::Account, "storage") => Self::Storage,
            _ => Self::Other,
        }
    }

    /// The node of an element of this array.
    fn element(self) -> Self {
        match self {
            Self::Validators => Self::Validator,
            _ => Self::Other,
        }
    }

    /// Rule 3a: the value an alloc or storage key names, when it is a
    /// well-formed address or slot (the 0x prefix optional, letters in any
    /// case, a slot left-padded to 32 bytes). A key that is not well formed
    /// is compared as written; the genesis reader refuses it anyway.
    fn data_key(self, key: &str) -> Option<String> {
        let digits = key
            .strip_prefix("0x")
            .or_else(|| key.strip_prefix("0X"))
            .unwrap_or(key);
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        match self {
            Self::Alloc if digits.len() == 40 => Some(digits.to_ascii_lowercase()),
            Self::Storage if (1..=64).contains(&digits.len()) => {
                Some(format!("{:0>64}", digits.to_ascii_lowercase()))
            }
            _ => None,
        }
    }
}

/// The token-level scan behind the AM39 key and literal rules.
struct Scan<'p> {
    node: Node,
    path: &'p str,
}

impl<'de> DeserializeSeed<'de> for Scan<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl Scan<'_> {
    fn number<E: de::Error>(&self, number: impl fmt::Display, too_large: bool) -> Result<(), E> {
        if too_large {
            return Err(E::custom(format!(
                "{}: JSON number {number} exceeds 2^53-1; write it as a string (AM39)",
                self.path
            )));
        }
        Ok(())
    }
}

impl<'de> Visitor<'de> for Scan<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<(), E> {
        self.number(value, value > PROFILE1_MAX_JSON_NUMBER)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<(), E> {
        self.number(value, value.unsigned_abs() > PROFILE1_MAX_JSON_NUMBER)
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<(), E> {
        self.number(value, value > u128::from(PROFILE1_MAX_JSON_NUMBER))
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> Result<(), E> {
        self.number(
            value,
            value.unsigned_abs() > u128::from(PROFILE1_MAX_JSON_NUMBER),
        )
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        // 2^53-1 is exact in f64; a literal that rounds above it is refused.
        self.number(
            value,
            value.is_nan() || value.abs() > PROFILE1_MAX_JSON_NUMBER as f64,
        )
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let path = format!("{}[]", self.path);
        while seq
            .next_element_seed(Scan {
                node: self.node.element(),
                path: &path,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let spec_keys = self.node.spec_keys();
        let mut seen = HashSet::new();
        let mut named: HashMap<String, String> = HashMap::new();
        while let Some(key) = map.next_key::<String>()? {
            if seen.contains(&key) {
                return Err(de::Error::custom(format!(
                    "{}: duplicate key {key:?} refused (AM39)",
                    self.path
                )));
            }
            if let Some(spec) = spec_keys
                .iter()
                .find(|spec| **spec != key && spec.eq_ignore_ascii_case(&key))
            {
                return Err(de::Error::custom(format!(
                    "{}: key {key:?} differs only in case from {spec:?}: refused, not normalised (AM39)",
                    self.path
                )));
            }
            if let Some(value) = self.node.data_key(&key) {
                if let Some(other) = named.get(&value) {
                    let what = if self.node == Node::Alloc {
                        "address"
                    } else {
                        "storage slot"
                    };
                    return Err(de::Error::custom(format!(
                        "{}: duplicate key {key:?} refused: names the same {what} as {other:?} (AM39 rule 3a)",
                        self.path
                    )));
                }
                named.insert(value, key.clone());
            }
            let child = self.node.child(&key);
            // Alloc addresses and storage slots are data: their paths name
            // the object kind ("alloc.*", "alloc.*.storage"), as gov5's do.
            let path = match self.node {
                Node::Top => key.clone(),
                Node::Alloc | Node::Storage => format!("{}.*", self.path),
                _ => format!("{}.{key}", self.path),
            };
            map.next_value_seed(Scan {
                node: child,
                path: &path,
            })?;
            seen.insert(key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_integers() {
        for (text, value) in [
            ("0", 0u64),
            ("7", 7),
            ("0x0", 0),
            ("0x1f", 31),
            ("0x1F", 31),
            ("0xaB", 171),
        ] {
            assert_eq!(
                parse_canonical_uint_str(text),
                Some(U256::from(value)),
                "{text}"
            );
        }
        for text in [
            "", "00", "007", "0x00", "0x01", "0x", "0X1f", "+1", "-1", " 1", "1 ", "1.0", "1e3",
            "0x1g", "1_0",
        ] {
            assert_eq!(parse_canonical_uint_str(text), None, "{text:?}");
        }
    }

    #[test]
    fn widths_and_literals() {
        assert!(am39_uint(&json!(PROFILE1_MAX_JSON_NUMBER), 64).is_ok());
        let error = am39_uint(&json!(PROFILE1_MAX_JSON_NUMBER + 1), 64).unwrap_err();
        assert!(error.contains("exceeds 2^53-1"), "{error}");
        assert!(am39_uint(&json!("18446744073709551615"), 64).is_ok());
        assert!(
            am39_uint(&json!("18446744073709551616"), 64)
                .unwrap_err()
                .contains("64 bits")
        );
        assert!(
            am39_uint(
                &json!("0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
                256
            )
            .is_ok()
        );
        assert!(
            am39_uint(
                &json!("0x1ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
                256
            )
            .is_err()
        );
        assert!(am39_uint(&json!(256), 8).is_err());
        for bad in [json!(-1), json!(1.5), json!(true), json!(null)] {
            assert!(am39_uint(&bad, 64).is_err(), "{bad}");
        }
    }

    #[test]
    fn number_literal_scan() {
        assert!(
            check_profile1_genesis_text(r#"{"a":[9007199254740991,-9007199254740991,1.5]}"#)
                .is_ok()
        );
        for text in [
            r#"{"a":9007199254740992}"#,
            r#"{"a":[-9007199254740992]}"#,
            r#"{"a":1e300}"#,
            r#"{"a":18446744073709551616}"#,
        ] {
            let error = check_profile1_genesis_text(text).unwrap_err().to_string();
            assert!(error.contains("exceeds 2^53-1"), "{text}: {error}");
        }
    }

    #[test]
    fn key_scan() {
        let error = check_profile1_genesis_text(r#"{"x":{"y":{"a":1,"a":2}}}"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("x.y: duplicate key \"a\""), "{error}");
        let error = check_profile1_genesis_text(r#"{"config":{"N42Profile":1}}"#)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("differs only in case from \"n42Profile\""),
            "{error}"
        );
        let error = check_profile1_genesis_text(r#"{"ExtraData":"0x"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("differs only in case from \"extraData\""),
            "{error}"
        );
        // Keys that are data have no spec names; only duplicates count.
        assert!(check_profile1_genesis_text(r#"{"x":{"ChainId":1,"chainid":2}}"#).is_ok());
        assert!(check_profile1_genesis_text(r#"{"a":1} x"#).is_err());
    }

    #[test]
    fn alloc_and_storage_keys_compare_as_values() {
        let address = "42e9819036f61bF665D5f727E8C03121f12f586e";
        for (first, second) in [
            (
                format!("0x{address}"),
                format!("0x{}", address.to_ascii_lowercase()),
            ),
            (format!("0x{address}"), address.to_owned()),
            (format!("0X{address}"), format!("0x{address}")),
        ] {
            let text = format!(r#"{{"alloc":{{"{first}":{{}},"{second}":{{}}}}}}"#);
            let error = check_profile1_genesis_text(&text).unwrap_err().to_string();
            assert!(error.contains("names the same address"), "{error}");
        }
        let long = format!("0x{:0>64}", "1");
        let text = format!(
            r#"{{"alloc":{{"0x{address}":{{"storage":{{"0x1":"0x2","{long}":"0x2"}}}}}}}}"#
        );
        let error = check_profile1_genesis_text(&text).unwrap_err().to_string();
        assert!(error.contains("names the same storage slot"), "{error}");
        // Distinct accounts may use the same slot.
        let text = format!(
            r#"{{"alloc":{{"0x{address}":{{"storage":{{"0x1":"0x2"}}}},"0x{:0>40}":{{"storage":{{"0x1":"0x2"}}}}}}}}"#,
            "1"
        );
        assert!(check_profile1_genesis_text(&text).is_ok());
    }
}
