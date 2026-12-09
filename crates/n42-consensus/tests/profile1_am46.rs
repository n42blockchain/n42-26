//! n42-rs's AM46 vector (Profile 1 slot-anchored view timer;
//! `testdata/profile1/rs/AM46/vectors.json`, a byte-exact copy of n42-rs
//! 6c1926c70 `crates/n42/h2-consensus/testdata/profile1/AM46/`) against this
//! node's anchor, derivation and pacemaker. Every section runs:
//!
//! - `anchorRows` (17): `δ`, the anchor and `deadline = anchor + timeout(c)`.
//! - `derivation` (7): `profile1_effective_timeouts` gives the AM46 pair.
//! - `restart` (4): `deadline = anchor + base_eff` for every `c`.
//! - `unanchoredArms` (6): `now + base_eff`, never the anchored deadline
//!   (`anchor + timeout(c)` for the row with `c`: the entry into a view
//!   this member already sent a Timeout in).
//!
//! The same rows run through the engine's arms in
//! `src/protocol/state_machine.rs` (`am46_vector_*`). Each case prints
//! PASS/FAIL (`--nocapture`); the test fails if any fails.

use n42_chainspec::profile1::{
    profile1_effective_timeouts, profile1_view_timer_anchor_ms, profile1_view_timer_guard_ms,
};
use n42_consensus::protocol::Pacemaker;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of `vectors.json` as n42-rs published it (7326895c9; it replaced
/// 6c1926c70 with anchor row 17, view 1 on a fresh genesis, and a sixth
/// `unanchoredArms` row, the f+1 join that signs its own Timeout).
const AM46_SHA256: &str = "dce13f65b077e7243162de7fd05a850288181067f10282b78bdd11a1076d8aa3";

fn vector() -> Value {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1/rs/AM46");
    let raw = std::fs::read(dir.join("vectors.json")).expect("AM46 vector");
    assert_eq!(
        hex::encode(Sha256::digest(&raw)),
        AM46_SHA256,
        "AM46 is not n42-rs's byte-exact copy"
    );
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).expect("SHA256SUMS");
    assert!(
        sums.lines()
            .any(|line| line == format!("{AM46_SHA256}  vectors.json")),
        "SHA256SUMS names another vectors.json"
    );
    let v: Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(v["vector"], "AM46");
    v
}

fn number(value: &Value) -> u64 {
    value.as_u64().expect("a u64")
}

/// `(G, n, base_eff, max_eff)` from the vector's constants, with the
/// effective pair checked against the derivation.
fn constants(v: &Value) -> (u64, usize, u64, u64) {
    let k = &v["constants"];
    let (base, max) = (number(&k["baseTimeoutMs"]), number(&k["maxTimeoutMs"]));
    let n = number(&k["n"]) as usize;
    assert_eq!(Pacemaker::backoff_group_size(n), number(&k["g"]) as u32);
    let derived = profile1_effective_timeouts(8000, base, max);
    assert_eq!(
        derived,
        (number(&k["effectiveBaseMs"]), number(&k["effectiveMaxMs"]))
    );
    (number(&k["genesisTime"]), n, derived.0, derived.1)
}

/// The pacemaker a Profile-1 member of `n` runs on `(base_eff, max_eff)`.
fn pacemaker(n: usize, base: u64, max: u64) -> Pacemaker {
    let mut pacemaker = Pacemaker::with_committee_size(base, max, n);
    pacemaker.set_base_pinned(true);
    pacemaker
}

fn ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).expect("ms")
}

/// P as the anchor takes it: 0 is "header not held".
fn parent(row: &Value) -> Option<u64> {
    Some(number(&row["parentTime"])).filter(|&p| p != 0)
}

#[test]
fn am46_anchor_rows() {
    let v = vector();
    let (g, n, base, max) = constants(&v);
    let pm = pacemaker(n, base, max);
    let rows = v["anchorRows"].as_array().expect("anchorRows");
    assert_eq!(rows.len(), 17);
    let mut failed = Vec::new();
    for row in rows {
        let label = format!("row {} {}", row["row"], row["name"].as_str().expect("name"));
        let interval = number(&row["blockIntervalMs"]);
        let entry = number(&row["entryMs"]);
        let c = number(&row["c"]) as u32;
        let anchor = profile1_view_timer_anchor_ms(g, interval, parent(row), entry);
        let timeout = ms(pm.timeout_duration(c));
        let deadline = anchor + timeout;
        let mut pass = anchor == number(&row["anchorMs"])
            && timeout == number(&row["timeoutMs"])
            && deadline == number(&row["deadlineMs"]);
        // `deltaMs` is null where I = 0 (no anchor).
        if let Some(delta) = row["deltaMs"].as_u64() {
            pass &= profile1_view_timer_guard_ms(interval) == delta;
        } else {
            pass &= interval == 0 && anchor == entry;
        }
        println!(
            "{} {label}: anchor {anchor}, deadline {deadline}, vector {} / {}",
            if pass { "PASS" } else { "FAIL" },
            row["anchorMs"],
            row["deadlineMs"]
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

#[test]
fn am46_derivation_rows() {
    let v = vector();
    let rows = v["derivation"].as_array().expect("derivation");
    assert_eq!(rows.len(), 7);
    let mut failed = Vec::new();
    for row in rows {
        let label = format!("derivation {}", row["name"].as_str().expect("name"));
        let got = profile1_effective_timeouts(
            number(&row["blockIntervalMs"]),
            number(&row["baseTimeoutMs"]),
            number(&row["maxTimeoutMs"]),
        );
        let want = (
            number(&row["effectiveBaseMs"]),
            number(&row["effectiveMaxMs"]),
        );
        let pass = got == want;
        println!(
            "{} {label}: {got:?}, vector {want:?} (AM45 was {}, {})",
            if pass { "PASS" } else { "FAIL" },
            row["am45EffectiveBaseMs"],
            row["am45EffectiveMaxMs"]
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

#[test]
fn am46_restart_rows() {
    let v = vector();
    let (g, n, base, max) = constants(&v);
    let pm = pacemaker(n, base, max);
    let rows = v["restart"].as_array().expect("restart");
    assert_eq!(rows.len(), 4);
    let mut failed = Vec::new();
    for row in rows {
        let c = number(&row["c"]);
        let label = format!("restart c = {c}");
        let restart = number(&row["restartMs"]);
        let anchor =
            profile1_view_timer_anchor_ms(g, number(&row["blockIntervalMs"]), parent(row), restart);
        // Restart arms base_eff, not timeout(c).
        let deadline = anchor + ms(pm.timeout_duration(0));
        let pass = anchor == number(&row["anchorMs"]) && deadline == number(&row["deadlineMs"]);
        println!(
            "{} {label}: anchor {anchor}, deadline {deadline}, vector {}",
            if pass { "PASS" } else { "FAIL" },
            row["deadlineMs"]
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

#[test]
fn am46_unanchored_arm_rows() {
    let v = vector();
    let (g, n, base, max) = constants(&v);
    let pm = pacemaker(n, base, max);
    let rows = v["unanchoredArms"].as_array().expect("unanchoredArms");
    assert_eq!(rows.len(), 6);
    let mut failed = Vec::new();
    for row in rows {
        let label = format!("unanchored {}", row["arm"].as_str().expect("arm"));
        let now = number(&row["nowMs"]);
        let deadline = now + ms(pm.timeout_duration(0));
        // A row with `c` (a view entry) would have armed anchor + timeout(c).
        let c = row["c"].as_u64().unwrap_or(0) as u32;
        let anchored =
            profile1_view_timer_anchor_ms(g, number(&row["blockIntervalMs"]), parent(row), now)
                + ms(pm.timeout_duration(c));
        let pass =
            deadline == number(&row["deadlineMs"]) && anchored == number(&row["anchoredWouldBeMs"]);
        println!(
            "{} {label}: deadline {deadline} (anchored would be {anchored})",
            if pass { "PASS" } else { "FAIL" }
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}
