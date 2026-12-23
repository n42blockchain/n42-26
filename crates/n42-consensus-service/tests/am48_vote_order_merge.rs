//! The watermark merges of the shared vote-order table (AM48 5a') on the
//! vote log this node writes: with record `a` on disk, writing record `b`
//! leaves the row's result, never below either input. The row that merges
//! views runs in n42-consensus (`am48_restart_tests.rs`).

use n42_consensus::VoteLogWriter as _;
use n42_consensus_service::persistence::{FileVoteLog, load_vote_log};
use serde_json::Value;
use sha2::Digest as _;

const RAW: &[u8] = include_bytes!("../../n42-consensus/testdata/profile1/rs/AM48/vote_order.json");
const SHA256: &str = "a1138061a7e40e8f180648d56ee699747af4dfce9c5448aaaad4bf243b7f761b";

/// `(last_voted_view, last_commit_voted_view, timeout_view)`.
fn watermarks(value: &Value) -> [u64; 3] {
    ["last_voted_view", "last_commit_voted_view", "timeout_view"]
        .map(|field| value[field].as_u64().expect(field))
}

#[test]
fn shared_table_merge_watermarks() {
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(RAW)),
        SHA256
    );
    let file: Value = serde_json::from_slice(RAW).unwrap();
    let rows = file["merge_rows"].as_array().unwrap();
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "merge_takes_max_per_watermark",
            "restore_never_lowers_memory",
            "merge_view_and_entry"
        ]
    );
    for (name, row) in names.into_iter().zip(rows).take(2) {
        for (first, second) in [(&row["a"], &row["b"]), (&row["b"], &row["a"])] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            for record in [first, second] {
                // Opened anew for each record, as after a restart.
                let log = FileVoteLog::open(path.clone()).unwrap();
                let [voted, committed, timeout] = watermarks(record);
                log.record_vote(voted).unwrap();
                log.record_commit_vote(committed).unwrap();
                log.record_timeout(timeout).unwrap();
            }
            let held = load_vote_log(&path).unwrap();
            assert_eq!(
                [
                    held.last_voted_view,
                    held.last_commit_voted_view,
                    held.last_timeout_view
                ],
                watermarks(&row["result"]),
                "{name}"
            );
        }
    }
}
