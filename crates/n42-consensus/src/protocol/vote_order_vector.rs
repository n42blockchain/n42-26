//! The shared vote-order table of AM48 (sections 1.5a, 5a', 5b), read from
//! `testdata/profile1/rs/AM48/vote_order.json` (its SHA-256 checked). Every
//! field a row must have is read strictly, so another table shape fails.

use n42_primitives::consensus::ViewNumber;
use serde_json::Value;
use sha2::Digest as _;

const RAW: &[u8] = include_bytes!("../../testdata/profile1/rs/AM48/vote_order.json");
const SHA256: &str = "a1138061a7e40e8f180648d56ee699747af4dfce9c5448aaaad4bf243b7f761b";

/// The table's `section`, which has `rows` rows.
pub(super) fn section(section: &str, rows: usize) -> Vec<Value> {
    assert_eq!(hex::encode(sha2::Sha256::digest(RAW)), SHA256);
    let file: Value = serde_json::from_slice(RAW).unwrap();
    let list = file[section].as_array().expect(section).clone();
    assert_eq!(list.len(), rows, "{section}");
    list
}

pub(super) fn name(row: &Value) -> String {
    row["name"].as_str().expect("name").to_owned()
}

pub(super) fn view(row: &Value, field: &str) -> ViewNumber {
    row[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} in {row}"))
}

/// `(last_voted_view, last_commit_voted_view, timeout_view)`.
pub(super) fn watermarks(row: &Value) -> (ViewNumber, ViewNumber, ViewNumber) {
    let w = &row["watermarks"];
    (
        view(w, "last_voted_view"),
        view(w, "last_commit_voted_view"),
        view(w, "timeout_view"),
    )
}
