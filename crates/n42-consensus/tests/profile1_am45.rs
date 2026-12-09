//! n42-rs's AM45 vector (Profile 1 effective pacemaker timers;
//! `testdata/profile1/rs/AM45/vectors.json`, a byte-exact copy of n42-rs
//! d834ac440 `crates/n42/h2-consensus/testdata/profile1/AM45/`) against this
//! node's derivation and pacemaker:
//!
//! - `gov5Cases` (8) and `cases` (15): AM46 item 3 replaced AM45 item 1's
//!   base lift (`base_eff = base`), so `profile1_effective_timeouts(I, base,
//!   max)` gives the vector's pair only where AM45 lifted nothing; where it
//!   lifted the base, the AM46 pair `(base, max(max, 5·base))` is checked
//!   instead (AM46's own vector is `tests/profile1_am46.rs`).
//! - `backoff`: the pacemaker built from the vector's effective pair with a
//!   committee of `n` has group `g` and `timeout(c)` for `c = 0..10` (AM45
//!   items 2 and 3, unchanged by AM46). Rows with a timer above one day are
//!   derivation-only (AM45): only their effective pair is read.
//!
//! Each case prints PASS/FAIL (`--nocapture`); the test fails if any fails.

use n42_chainspec::profile1::profile1_effective_timeouts;
use n42_consensus::protocol::Pacemaker;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The largest timer AM45's back-off rows are normative for (one day).
const ARMABLE_MAX_MS: u64 = 86_400_000;

/// SHA-256 of `vectors.json` as n42-rs published it (d834ac440; unchanged
/// in the final AM45 text at 3394eb34d).
const AM45_SHA256: &str = "8c3c3ed243de7a92814684731cdb658407c38d386619cc47ff7d8ff927b6f825";

fn vector() -> Value {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1/rs/AM45");
    let raw = std::fs::read(dir.join("vectors.json")).expect("AM45 vector");
    assert_eq!(
        hex::encode(Sha256::digest(&raw)),
        AM45_SHA256,
        "AM45 is not n42-rs's byte-exact copy"
    );
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).expect("SHA256SUMS");
    assert!(
        sums.lines()
            .any(|line| line == format!("{AM45_SHA256}  vectors.json")),
        "SHA256SUMS names another vectors.json"
    );
    serde_json::from_slice(&raw).expect("json")
}

fn number(value: &Value) -> u64 {
    value.as_u64().expect("a u64")
}

/// `(I, base, max)` of a case and its expected effective pair.
fn case_rows(case: &Value) -> ((u64, u64, u64), (u64, u64)) {
    (
        (
            number(&case["blockIntervalMs"]),
            number(&case["baseTimeoutMs"]),
            number(&case["maxTimeoutMs"]),
        ),
        (
            number(&case["effectiveBaseMs"]),
            number(&case["effectiveMaxMs"]),
        ),
    )
}

#[test]
fn am45_cases_match_the_derivation() {
    let v = vector();
    assert_eq!(v["vector"], "AM45");
    let gov5 = v["gov5Cases"].as_array().expect("gov5Cases");
    let named = v["cases"].as_array().expect("cases");
    assert_eq!((gov5.len(), named.len()), (8, 15));
    let labelled = gov5
        .iter()
        .enumerate()
        .map(|(i, case)| (format!("gov5Cases[{i}]"), case))
        .chain(named.iter().map(|case| {
            (
                format!("cases {}", case["name"].as_str().expect("name")),
                case,
            )
        }));
    let mut failed = Vec::new();
    for (label, case) in labelled {
        let ((interval, base, max), am45) = case_rows(case);
        let got = profile1_effective_timeouts(interval, base, max);
        // AM46: the vector's pair where AM45 did not lift the base.
        let expected = if am45.0 == base {
            am45
        } else {
            (base, max.max(base.saturating_mul(5)))
        };
        let pass = got == expected;
        println!(
            "{} {label}: (I {interval}, base {base}, max {max}) -> {got:?}, expected {expected:?} (AM45 vector {am45:?})",
            if pass { "PASS" } else { "FAIL" }
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

#[test]
fn am45_backoff_matches_the_pacemaker() {
    let v = vector();
    let named = v["cases"].as_array().expect("cases");
    let rows = v["backoff"].as_array().expect("backoff");
    assert_eq!(rows.len(), 5);
    let mut failed = Vec::new();
    let mut derivation_only = 0;
    for row in rows {
        let name = row["case"].as_str().expect("case");
        let n = number(&row["n"]) as usize;
        let label = format!("backoff {name} n = {n}");
        let case = named
            .iter()
            .find(|case| case["name"] == name)
            .expect("the row's case");
        // The back-off rule on the vector's own effective pair (AM46 keeps
        // AM45 items 2 and 3; only the derivation of the pair changed).
        let (_, (base_eff, max_eff)) = case_rows(case);
        let mut pass = (base_eff, max_eff)
            == (
                number(&row["effectiveBaseMs"]),
                number(&row["effectiveMaxMs"]),
            );
        let by_c = row["timeoutMsByC"].as_array().expect("timeoutMsByC");
        assert_eq!(by_c.len(), 11, "{label}: c = 0..10");
        // AM45: back-off rows are normative only for armable values; a timer
        // above one day is derivation-only (base-saturates-5x).
        if by_c.iter().map(number).any(|ms| ms > ARMABLE_MAX_MS) {
            println!(
                "{} {label}: derivation only (timers above {ARMABLE_MAX_MS} ms are not armed)",
                if pass { "PASS" } else { "FAIL" }
            );
            if !pass {
                failed.push(label);
            }
            derivation_only += 1;
            continue;
        }
        let pacemaker = Pacemaker::with_committee_size(base_eff, max_eff, n);
        pass &= u64::from(pacemaker.backoff_group()) == number(&row["g"]);
        let got: Vec<u64> = (0..by_c.len() as u32)
            .map(|c| u64::try_from(pacemaker.timeout_duration(c).as_millis()).expect("u64 ms"))
            .collect();
        let expected: Vec<u64> = by_c.iter().map(number).collect();
        pass &= got == expected;
        println!(
            "{} {label}: g {}, timeout(c) {got:?}",
            if pass { "PASS" } else { "FAIL" },
            pacemaker.backoff_group()
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
    assert_eq!(
        derivation_only, 1,
        "only base-saturates-5x is derivation-only"
    );
}
