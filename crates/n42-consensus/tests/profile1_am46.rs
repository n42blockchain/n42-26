//! n42-rs's AM46 vector with the AM46a values (Profile 1 slot-anchored view
//! timer; `testdata/profile1/rs/AM46/vectors.json`, a byte-exact copy of
//! n42-rs 2b1301613 `crates/n42/h2-consensus/testdata/profile1/AM46/`)
//! against this node's anchor, margin, derivation and pacemaker. This build
//! runs AM46a: `deadline = max(entry + timeout(c), anchor + m(c))`. The
//! vector keeps AM46's `deadlineMs` beside AM46a's fields; both are checked
//! (AM46's as `anchor + timeout(c)`, the value this build no longer arms).
//!
//! - `anchorRows` (17): `δ`, the anchor, `am46aMarginMs`, `am46aDeadlineMs`
//!   and `am46aTerm`.
//! - `derivation` (7): `profile1_effective_timeouts` gives the AM46 pair.
//! - `restart` (4): AM46's `anchor + base_eff`; the AM46a restart arm is in
//!   `am46a.restart`.
//! - `unanchoredArms` (6): `now + base_eff`, never an anchored deadline.
//! - `am46a.rows` (75) and `am46a.restart` (15): AM46a's deadline, margin
//!   and the winning side of the `max`, on five shapes.
//!
//! The same rows run through the engine's arms in
//! `src/protocol/state_machine.rs` (`am46_vector_*`, `am46a_vector_*`). Each
//! case prints PASS/FAIL (`--nocapture`); the test fails if any fails.

use n42_chainspec::profile1::{
    profile1_effective_timeouts, profile1_view_timer_anchor_ms, profile1_view_timer_deadline_ms,
    profile1_view_timer_guard_ms, profile1_view_timer_margin_ms,
};
use n42_consensus::protocol::Pacemaker;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of `vectors.json` as n42-rs published it (2b1301613: AM46a's
/// fields on the 17 anchor rows and the section `am46a`; AM46's values are
/// unchanged from 7326895c9).
const AM46_SHA256: &str = "a5c49ed582b0d98cefdd5c11a679050bc3894e17d30556b9d9fd2e9e7a64d8ad";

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

/// Which side of AM46a's `max` gives the deadline, as the vector names it.
fn term(entry: u64, anchor: u64, timeout: u64, margin: u64) -> &'static str {
    match (entry + timeout).cmp(&(anchor + margin)) {
        std::cmp::Ordering::Greater => "entry+timeout",
        std::cmp::Ordering::Less => "anchor+margin",
        std::cmp::Ordering::Equal => "tie",
    }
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
        let margin = profile1_view_timer_margin_ms(timeout, interval, base);
        let deadline = profile1_view_timer_deadline_ms(entry, anchor, timeout, interval, base);
        let mut pass = anchor == number(&row["anchorMs"])
            && timeout == number(&row["timeoutMs"])
            // AM46's column: the whole timeout after the anchor.
            && anchor + timeout == number(&row["deadlineMs"])
            && margin == number(&row["am46aMarginMs"])
            && deadline == number(&row["am46aDeadlineMs"])
            && term(entry, anchor, timeout, margin) == row["am46aTerm"].as_str().expect("term");
        // `deltaMs` is null where I = 0 (no anchor).
        if let Some(delta) = row["deltaMs"].as_u64() {
            pass &= profile1_view_timer_guard_ms(interval) == delta;
        } else {
            pass &= interval == 0 && anchor == entry;
        }
        println!(
            "{} {label}: anchor {anchor}, margin {margin}, deadline {deadline}, vector {} / {}",
            if pass { "PASS" } else { "FAIL" },
            row["anchorMs"],
            row["am46aDeadlineMs"]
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
        // AM46's column: restart arms anchor + base_eff, not timeout(c).
        // (AM46a's restart arm: `am46a_restart_rows`.)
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

/// The pacemaker of an `am46a` row's shape: the effective pair of its
/// genesis timers, `n` members.
fn shape_pacemaker(row: &Value) -> (Pacemaker, u64) {
    let interval = number(&row["blockIntervalMs"]);
    let base = number(&row["baseTimeoutMs"]);
    let max = row["maxTimeoutMs"].as_u64().unwrap_or(base * 5);
    let (base_eff, max_eff) = profile1_effective_timeouts(interval, base, max);
    let n = row["n"].as_u64().unwrap_or(7) as usize;
    (pacemaker(n, base_eff, max_eff), base_eff)
}

/// `am46a.rows` (75): the deadline, the margin and the winning side of the
/// `max`, and item 2's bounds, on every shape, entry and back-off step.
#[test]
fn am46a_rows() {
    let v = vector();
    let g = number(&v["constants"]["genesisTime"]);
    let rows = v["am46a"]["rows"].as_array().expect("am46a rows");
    assert_eq!(rows.len(), 75);
    let mut failed = Vec::new();
    for row in rows {
        let label = format!("am46a {} {} c={}", row["shape"], row["entry"], row["c"]);
        let interval = number(&row["blockIntervalMs"]);
        let entry = number(&row["entryMs"]);
        let (pm, base_eff) = shape_pacemaker(row);
        assert_eq!(
            Pacemaker::backoff_group_size(number(&row["n"]) as usize),
            number(&row["g"]) as u32
        );
        let anchor = profile1_view_timer_anchor_ms(g, interval, parent(row), entry);
        let timeout = ms(pm.timeout_duration(number(&row["c"]) as u32));
        let margin = profile1_view_timer_margin_ms(timeout, interval, base_eff);
        let deadline = profile1_view_timer_deadline_ms(entry, anchor, timeout, interval, base_eff);
        let pass = anchor == number(&row["anchorMs"])
            && timeout == number(&row["timeoutMs"])
            && margin == number(&row["marginMs"])
            && deadline == number(&row["deadlineMs"])
            && term(entry, anchor, timeout, margin) == row["term"].as_str().expect("term")
            && anchor + timeout == number(&row["am46DeadlineMs"])
            && entry + timeout <= deadline
            && deadline <= anchor + timeout;
        println!(
            "{} {label}: margin {margin}, deadline {deadline}, vector {} ({})",
            if pass { "PASS" } else { "FAIL" },
            row["deadlineMs"],
            row["term"]
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

/// `am46a.restart` (15): `max(now + base_eff, anchor + m(0))`.
#[test]
fn am46a_restart_rows() {
    let v = vector();
    let g = number(&v["constants"]["genesisTime"]);
    let rows = v["am46a"]["restart"].as_array().expect("am46a restart");
    assert_eq!(rows.len(), 15);
    let mut failed = Vec::new();
    for row in rows {
        let label = format!("am46a restart {} {}", row["shape"], row["entry"]);
        let interval = number(&row["blockIntervalMs"]);
        let restart = number(&row["restartMs"]);
        let (pm, base_eff) = shape_pacemaker(row);
        let anchor = profile1_view_timer_anchor_ms(g, interval, parent(row), restart);
        let timeout = ms(pm.timeout_duration(0));
        let margin = profile1_view_timer_margin_ms(timeout, interval, base_eff);
        let deadline =
            profile1_view_timer_deadline_ms(restart, anchor, timeout, interval, base_eff);
        let pass = timeout == base_eff
            && anchor == number(&row["anchorMs"])
            && margin == number(&row["marginMs"])
            && deadline == number(&row["deadlineMs"])
            && anchor + timeout == number(&row["am46DeadlineMs"]);
        println!(
            "{} {label}: deadline {deadline}, vector {}",
            if pass { "PASS" } else { "FAIL" },
            row["deadlineMs"]
        );
        if !pass {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

/// The margin in integer milliseconds: `min(T, ceil(T·I / (2·base_eff)))`.
/// The 7001 ms slot pins the rounding (a floor would give 3500 and 7000);
/// `I = 0` gives 0; `base < I / 2` is capped at `T`; huge values saturate
/// at the cap instead of wrapping.
#[test]
fn am46a_margin_rounding_and_caps() {
    assert_eq!(profile1_view_timer_margin_ms(6000, 7001, 6000), 3501);
    assert_eq!(profile1_view_timer_margin_ms(12_000, 7001, 6000), 7001);
    assert_eq!(profile1_view_timer_margin_ms(24_000, 7001, 6000), 14_002);
    assert_eq!(profile1_view_timer_margin_ms(30_000, 7001, 6000), 17_503);
    assert_eq!(profile1_view_timer_margin_ms(1, 1, 1), 1);
    assert_eq!(profile1_view_timer_margin_ms(3, 1, 2), 1);
    assert_eq!(profile1_view_timer_margin_ms(6000, 0, 6000), 0);
    assert_eq!(profile1_view_timer_margin_ms(3000, 8000, 3000), 3000);
    assert_eq!(profile1_view_timer_margin_ms(6000, 8000, 0), 6000);
    assert_eq!(
        profile1_view_timer_margin_ms(u64::MAX, u64::MAX, 1),
        u64::MAX
    );
    assert_eq!(profile1_view_timer_margin_ms(u64::MAX, 2, u64::MAX), 1);
    // m(0) = ceil(I / 2) when base_eff >= I / 2: the margin AM45's lift gave.
    for (interval, base) in [
        (8000u64, 12_000u64),
        (8000, 6000),
        (8000, 4000),
        (7001, 6000),
    ] {
        assert_eq!(
            profile1_view_timer_margin_ms(base, interval, base),
            interval.div_ceil(2)
        );
    }
}

/// The Profile-1 geneses (I 8000, base 6000, max 30000): timeouts 6 / 12 /
/// 24 / 30 s have margins 4 / 8 / 16 / 20 s. A view entered at a slot start
/// `t` after a commit expires at `t + 12 s` (AM46: `t + 14 s`); the anchor
/// term can win only on the first two steps.
#[test]
fn am46a_g6_steps() {
    let (base, max) = profile1_effective_timeouts(8000, 6000, 30_000);
    let pm = pacemaker(7, base, max);
    let g = 1_700_000_000u64;
    let slot = g * 1000 + 800_000;
    let steps = [
        (0u32, 6000u64, 4000u64),
        (3, 12_000, 8000),
        (6, 24_000, 16_000),
        (9, 30_000, 20_000),
    ];
    for (c, timeout, margin) in steps {
        assert_eq!(ms(pm.timeout_duration(c)), timeout, "c = {c}");
        assert_eq!(profile1_view_timer_margin_ms(timeout, 8000, base), margin);
        // Entered at the slot start `slot`, on the block of the slot before
        // it: the anchor is the next slot start.
        let anchor = profile1_view_timer_anchor_ms(g, 8000, Some(g + 800), slot);
        assert_eq!(anchor, slot + 8000);
        let deadline = profile1_view_timer_deadline_ms(slot, anchor, timeout, 8000, base);
        let anchor_wins = timeout < 8000 + margin;
        assert_eq!(anchor_wins, c <= 3, "c = {c}");
        assert_eq!(
            deadline,
            if anchor_wins {
                slot + 8000 + margin
            } else {
                slot + timeout
            },
            "c = {c}"
        );
    }
    assert_eq!(
        profile1_view_timer_deadline_ms(slot, slot + 8000, 6000, 8000, base),
        slot + 12_000
    );
}

/// Item 2's properties over every back-off step and a sweep of entry
/// offsets through two slots (1 ms steps around the boundaries and around
/// `boundary − δ`, 37 ms steps elsewhere), with the header held and not:
///
/// - P1: `entry + timeout(c) <= deadline <= anchor + timeout(c)`.
/// - P2: with `base >= ceil(3I / 2)` the deadline is `entry + timeout(c)`
///   exactly (chain 94: 12 / 24 / 48 / 60 s), also for an entry inside δ
///   before a boundary, where the anchor is the following slot, capped at
///   `entry + I`.
/// - With `base < 1.5·I` the deadline is at least `m(c)` after the anchor.
#[test]
fn am46a_properties() {
    let g = 1_700_000_000u64;
    let shapes: [(u64, u64, u64, bool); 7] = [
        (8000, 12_000, 60_000, true),
        (8000, 12_001, 60_000, true),
        (7001, 10_502, 60_000, true),
        (8000, 11_999, 60_000, false),
        (8000, 6000, 30_000, false),
        (7001, 6000, 30_000, false),
        (8000, 3000, 15_000, false),
    ];
    for (interval, base, max, am45_exact) in shapes {
        assert_eq!(base >= (3 * interval).div_ceil(2), am45_exact);
        let (base_eff, max_eff) = profile1_effective_timeouts(interval, base, max);
        let pm = pacemaker(7, base_eff, max_eff);
        let guard = profile1_view_timer_guard_ms(interval);
        let slot0 = g * 1000 + 100 * interval;
        let mut offsets: Vec<u64> = (0..2 * interval).step_by(37).collect();
        for boundary in [0, interval, 2 * interval] {
            for d in 0..=3 {
                offsets.push(boundary + d);
                offsets.push((boundary + interval).saturating_sub(d + 1));
                offsets.push((boundary + interval).saturating_sub(guard + d));
                offsets.push((boundary + interval - guard) + d);
                offsets.push(boundary + interval - guard / 2);
            }
        }
        for c in 0..=15u32 {
            let timeout = ms(pm.timeout_duration(c));
            let margin = profile1_view_timer_margin_ms(timeout, interval, base_eff);
            assert!(margin <= timeout);
            for &offset in &offsets {
                let entry = slot0 + offset;
                // Parent stamped in the slot before slot0 (a fresh commit),
                // an old parent, and no header (P = 0).
                for parent in [Some(slot0 / 1000 - 1), Some(g + 8), None] {
                    let anchor = profile1_view_timer_anchor_ms(g, interval, parent, entry);
                    assert!(entry <= anchor && anchor <= entry + interval, "the cap");
                    let deadline =
                        profile1_view_timer_deadline_ms(entry, anchor, timeout, interval, base_eff);
                    let at = format!("I {interval} base {base} c {c} offset {offset} P {parent:?}");
                    assert!(entry + timeout <= deadline, "P1 lower: {at}");
                    assert!(deadline <= anchor + timeout, "P1 upper: {at}");
                    assert!(deadline >= anchor + margin, "margin: {at}");
                    if am45_exact {
                        assert_eq!(deadline, entry + timeout, "P2: {at}");
                    }
                }
            }
        }
    }
    // The pacemaker's arm is the same rule: chain 94's shape, entered 500
    // ms inside δ before a boundary (anchor delay capped at I).
    let mut pm = pacemaker(7, 12_000, 60_000);
    let anchor = n42_consensus::protocol::SlotAnchor {
        delay: std::time::Duration::from_millis(8000),
        block_interval_ms: 8000,
    };
    for (c, timeout) in [
        (0u32, 12_000u64),
        (3, 24_000),
        (6, 48_000),
        (9, 60_000),
        (30, 60_000),
    ] {
        pm.reset_for_view_anchored(9, c, anchor);
        assert_eq!(ms(pm.armed_deadline_delay()), timeout, "chain 94, c = {c}");
        assert_eq!(ms(pm.armed_timeout()), timeout);
    }
    pm.reset_for_restart_anchored(9, anchor);
    assert_eq!(ms(pm.armed_deadline_delay()), 12_000);
    // G6: the anchor term wins on the first two steps.
    let mut pm = pacemaker(7, 6000, 30_000);
    for (c, delay) in [(0u32, 12_000u64), (3, 16_000), (6, 24_000), (9, 30_000)] {
        pm.reset_for_view_anchored(9, c, anchor);
        assert_eq!(ms(pm.armed_deadline_delay()), delay, "G6, c = {c}");
    }
    // Unanchored: the timeout from now.
    pm.reset_for_view(9, 3);
    assert_eq!(ms(pm.armed_deadline_delay()), 12_000);
    assert_eq!(pm.armed_margin(), std::time::Duration::ZERO);
}
