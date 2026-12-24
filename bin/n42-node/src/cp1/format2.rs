//! `n42-cp1-bundle/2`: what it asks beyond `/1`.
//!
//! Every field and each of the eight files is mandatory, block P comes in full
//! and is checked like block P+1, `codes.bin` holds every contract code once,
//! and `next_state_root` is the exporter's statement about P+1. The rows of
//! `state.jsonl` have one form each. The name of the format alone decides: a
//! `/1` bundle that also holds the new parts is read as `/1`.

use super::*;
use serde::de::{Deserializer, Error as _, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;
use std::collections::HashMap;

/// The second manifest format a Profile-1 reader accepts.
pub const FORMAT_2: &str = "n42-cp1-bundle/2";
/// Block P in full, the wire form of [`NEXT_BLOCK`].
pub const BLOCK: &str = "block.rlp";
/// Every contract code of the state once.
pub const CODES: &str = "codes.bin";
/// The state root after P+1, as the exporter computed it.
pub const NEXT_STATE_ROOT: &str = "next_state_root";
/// `files_sha256` names exactly these.
pub const FORMAT_2_FILES: [&str; 8] = [
    STATE,
    HEADER,
    NEXT_HEADER,
    COMMIT_QC,
    BLOCK,
    NEXT_BLOCK,
    QMDB,
    CODES,
];
/// The lowest pivot of a `/2` bundle. Its Commit QC is on block P+1 exactly.
pub const FORMAT_2_LOWEST_PIVOT: u64 = 2;
/// The longest code `codes.bin` may hold.
pub const MAX_CODE_SIZE: u32 = 16 << 20;
/// Printed for a `/1` bundle with parts of `/2`; `{parts}` are their names.
pub const NEW_PARTS_IGNORED: &str =
    "bundle format n42-cp1-bundle/1: ignored and NOT checked: {parts}";

const FILES_FIELD: &str = "files_sha256";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldForm {
    Text,
    Integer,
    Hash,
    Flag,
    Files,
}

/// Every field of the manifest and its form. All are mandatory; a field that
/// is not here is ignored.
pub const FORMAT_2_FIELDS: [(&str, FieldForm); 22] = [
    ("format", FieldForm::Text),
    ("chain_id", FieldForm::Integer),
    ("genesis_hash", FieldForm::Hash),
    ("pivot_number", FieldForm::Integer),
    ("pivot_hash", FieldForm::Hash),
    ("post_state_root", FieldForm::Hash),
    (NEXT_STATE_ROOT, FieldForm::Hash),
    ("deferred_depth", FieldForm::Integer),
    ("root_label", FieldForm::Text),
    ("anchor_qc_view", FieldForm::Integer),
    ("anchor_block_number", FieldForm::Integer),
    ("anchor_block_hash", FieldForm::Hash),
    ("anchor_domain", FieldForm::Text),
    ("anchor_lowest_header", FieldForm::Integer),
    ("accounts", FieldForm::Integer),
    ("storage_slots", FieldForm::Integer),
    ("qmdb_live_leaves", FieldForm::Integer),
    (NEXT_SLOT, FieldForm::Integer),
    (EMPTY_COUNTS_COMPLETE, FieldForm::Flag),
    ("empty_accounts", FieldForm::Integer),
    ("empty_accounts_with_storage", FieldForm::Integer),
    ("retained_empty", FieldForm::Integer),
];

/// `digits` hex digits after `0x`.
pub(super) fn is_hex(text: &str, digits: usize) -> bool {
    text.strip_prefix("0x")
        .is_some_and(|hex| hex.len() == digits && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The manifest's names and values as written; a name twice is an error, in
/// the object itself and in `files_sha256`.
struct Object(BTreeMap<String, Value>);

impl<'de> serde::Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Names;
        impl<'de> Visitor<'de> for Names {
            type Value = Object;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
                let mut values = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    let value = if name == FILES_FIELD {
                        let files = map
                            .next_value::<Object>()
                            .map_err(|error| A::Error::custom(format!("{name}: {error}")))?;
                        Value::Object(files.0.into_iter().collect())
                    } else {
                        map.next_value()?
                    };
                    if values.contains_key(&name) {
                        return Err(A::Error::custom(format!("{name} stands twice")));
                    }
                    values.insert(name, value);
                }
                Ok(Object(values))
            }
        }
        deserializer.deserialize_map(Names)
    }
}

/// The form of a `/2` manifest: every field of [`FORMAT_2_FIELDS`] and
/// `files_sha256` with exactly [`FORMAT_2_FILES`]. The values are compared
/// later, each with what it names.
pub(super) fn check_manifest_form(bytes: &[u8]) -> eyre::Result<()> {
    let Object(fields) =
        serde_json::from_slice(bytes).map_err(|error| eyre::eyre!("{MANIFEST}: {error}"))?;
    let files = (FILES_FIELD, FieldForm::Files);
    for (name, form) in FORMAT_2_FIELDS.into_iter().chain([files]) {
        let Some(value) = fields.get(name) else {
            eyre::bail!("the manifest has no {name}, which {FORMAT_2} needs");
        };
        let (right, needs) = match form {
            FieldForm::Text => (value.is_string(), "a text"),
            FieldForm::Integer => (value.is_u64(), "an integer from 0 to 2^64 - 1"),
            FieldForm::Hash => (
                value.as_str().is_some_and(|text| is_hex(text, 64)),
                "0x and 64 hex digits",
            ),
            FieldForm::Flag => (value.is_boolean(), "true or false"),
            FieldForm::Files => (value.is_object(), "an object"),
        };
        if !right {
            eyre::bail!("the manifest's {name} is {value}, not {needs}");
        }
    }
    if fields[EMPTY_COUNTS_COMPLETE] != Value::Bool(true) {
        return Err(fields_differ(&[field_differs(
            EMPTY_COUNTS_COMPLETE,
            &fields[EMPTY_COUNTS_COMPLETE],
            &true,
        )]));
    }
    let files = fields[FILES_FIELD].as_object().expect("checked above");
    for name in FORMAT_2_FILES {
        let Some(sum) = files.get(name) else {
            eyre::bail!("the manifest lists no sha256 for {name}, which {FORMAT_2} needs");
        };
        let right = sum
            .as_str()
            .is_some_and(|sum| sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()));
        if !right {
            eyre::bail!("the manifest's sha256 for {name} is {sum}, not 64 hex digits");
        }
    }
    if let Some(name) = files
        .keys()
        .find(|name| !FORMAT_2_FILES.contains(&name.as_str()))
    {
        eyre::bail!("the manifest lists {name:?}, which is no file of {FORMAT_2}");
    }
    Ok(())
}

impl Manifest {
    pub fn is_format_2(&self) -> bool {
        self.format == FORMAT_2
    }

    /// The line for `/2`'s [`NEXT_STATE_ROOT`]: nothing here compares it.
    pub fn next_state_root_line(&self) -> Option<String> {
        let root = self.extra.get(NEXT_STATE_ROOT)?.as_str()?;
        self.is_format_2().then(|| {
            format!(
                "bundle: {NEXT_STATE_ROOT} {root} (stated by the exporter, not verified: block P+1 was not run)"
            )
        })
    }

    /// The line for a `/1` bundle in `dir` that also holds parts of `/2`.
    pub fn ignored_parts_line(&self, dir: &Path) -> Option<String> {
        if self.is_format_2() {
            return None;
        }
        let mut parts = Vec::new();
        if self.files_sha256.contains_key(CODES) || dir.join(CODES).symlink_metadata().is_ok() {
            parts.push(CODES);
        }
        if self.extra.contains_key(NEXT_STATE_ROOT) {
            parts.push(NEXT_STATE_ROOT);
        }
        (!parts.is_empty()).then(|| NEW_PARTS_IGNORED.replace("{parts}", &parts.join(", ")))
    }
}

/// The root line of `state.jsonl`: the root and nothing else.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RootLineForm {
    root: String,
}

pub(super) fn check_root_line_form(line: &str) -> eyre::Result<()> {
    let RootLineForm { root } = serde_json::from_str(line)?;
    eyre::ensure!(
        is_hex(&root, 64),
        "root is {root:?}, not 0x and 64 hex digits"
    );
    Ok(())
}

/// One row of `state.jsonl`: no key but these, none twice, each a text.
/// `storage` is looked at by the reader's own pass over the slots.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RowForm {
    address: String,
    #[serde(default, deserialize_with = "text")]
    balance: Option<String>,
    #[serde(default, deserialize_with = "text")]
    nonce: Option<String>,
    #[serde(default, deserialize_with = "text")]
    code: Option<String>,
    #[serde(default, rename = "storage")]
    _storage: IgnoredAny,
}

/// A text; `null` is none.
fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Some)
}

pub(super) fn check_row_form(line: &str) -> eyre::Result<()> {
    let row: RowForm = serde_json::from_str(line)?;
    eyre::ensure!(
        is_hex(&row.address, 40),
        "address is {:?}, not 0x and 40 hex digits",
        row.address
    );
    for (name, value) in [("balance", &row.balance), ("nonce", &row.nonce)] {
        if let Some(value) = value {
            let digits = value.len().saturating_sub(2);
            eyre::ensure!(
                digits > 0 && is_hex(value, digits),
                "{name} is {value:?}, not a hex quantity"
            );
        }
    }
    if let Some(code) = &row.code {
        let digits = code.len().saturating_sub(2);
        eyre::ensure!(
            digits.is_multiple_of(2) && is_hex(code, digits),
            "code is not 0x and two hex digits for each byte"
        );
    }
    Ok(())
}

/// The code hashes that the tree's live accounts name. Only an account's
/// value is longer than a storage value's 32 bytes; bit 8 of its first byte
/// says that it ends in a code hash.
fn live_code_hashes(tree: &QmdbLeafTree) -> HashMap<B256, bool> {
    tree.live_values()
        .filter(|(_, value)| value.len() > 32 && value[0] & 8 != 0)
        .map(|(_, value)| (B256::from_slice(&value[value.len() - 32..]), false))
        .collect()
}

/// `codes.bin`: records of a u32 little-endian length and the code, strictly
/// ascending by code hash, exactly the codes the live accounts name. Returns
/// how many. The import takes the codes from `state.jsonl`, whose rows are
/// bound to the same hashes.
pub fn check_codes(path: &Path, tree: &QmdbLeafTree) -> eyre::Result<u64> {
    let file =
        std::fs::File::open(path).map_err(|error| eyre::eyre!("{}: {error}", path.display()))?;
    let mut left = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut wanted = live_code_hashes(tree);
    let mut last: Option<B256> = None;
    let mut code = Vec::new();
    let mut records = 0;
    while left > 0 {
        eyre::ensure!(
            left >= 4,
            "{CODES}: record {records} is cut: {left} bytes left"
        );
        let mut size = [0; 4];
        reader.read_exact(&mut size)?;
        left -= 4;
        let size = u32::from_le_bytes(size);
        eyre::ensure!(
            (1..=MAX_CODE_SIZE).contains(&size),
            "{CODES}: record {records} has the length {size}, not 1 to {MAX_CODE_SIZE}"
        );
        eyre::ensure!(
            u64::from(size) <= left,
            "{CODES}: record {records} has the length {size}, {left} bytes are left"
        );
        code.resize(size as usize, 0);
        reader.read_exact(&mut code)?;
        left -= u64::from(size);
        let hash = keccak256(&code);
        if let Some(last) = last {
            eyre::ensure!(hash != last, "{CODES}: the code {hash} stands twice");
            eyre::ensure!(
                hash > last,
                "{CODES}: the code {hash} comes after {last}, not in ascending order"
            );
        }
        last = Some(hash);
        match wanted.get_mut(&hash) {
            Some(found) => *found = true,
            None => eyre::bail!("{CODES}: no live account names the code {hash}"),
        }
        records += 1;
    }
    if let Some((hash, _)) = wanted.iter().find(|(_, found)| !**found) {
        eyre::bail!("{CODES}: the code {hash}, which a live account names, is missing");
    }
    Ok(records)
}
