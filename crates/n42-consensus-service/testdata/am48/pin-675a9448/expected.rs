// What each pin-675a9448 fixture restores through this tree (included by
// tests/am48_pin_fixture.rs). Values read from the fixtures, which the
// AM48 step-3 mini-cell captured on 2026-12-09.
struct Expected {
    snapshot_view: u64,
    /// (lvv, lcvv, tv) from vote_log.bin.
    watermarks: (u64, u64, u64),
    lock_view: Option<u64>,
    committed_view: u64,
    /// The journalled entry record (kind, certificate view).
    entry_record: Option<(&'static str, u64)>,
    /// The view it enters.
    entry_view: Option<u64>,
    /// The pin's restart view (the snapshot view).
    pin_restart_view: u64,
    /// The AM48 1.5b restart view (step 3).
    am48_restart_view: u64,
}

const EXPECTED: [(&str, Expected); 4] = [
    // SIGTERM: the snapshot is already one view above every watermark.
    (
        "term",
        Expected {
            snapshot_view: 13,
            watermarks: (12, 12, 2),
            lock_view: Some(12),
            committed_view: 12,
            entry_record: Some(("QC", 11)),
            entry_view: Some(12),
            pin_restart_view: 13,
            am48_restart_view: 13,
        },
    ),
    // SIGKILL: the snapshot view (21) is one above the watermarks and the
    // entry (QC(19), entering 20).
    (
        "kill",
        Expected {
            snapshot_view: 21,
            watermarks: (20, 20, 2),
            lock_view: Some(20),
            committed_view: 20,
            entry_record: Some(("QC", 19)),
            entry_view: Some(20),
            pin_restart_view: 21,
            am48_restart_view: 21,
        },
    ),
    // SIGKILL after CommitVote(29) was durable, before Decide(29): lcvv = lock
    // view = 29, committed QC 28; the snapshot had already entered 29.
    (
        "r2",
        Expected {
            snapshot_view: 29,
            watermarks: (29, 29, 2),
            lock_view: Some(29),
            committed_view: 28,
            entry_record: Some(("QC", 28)),
            entry_view: Some(29),
            pin_restart_view: 29,
            am48_restart_view: 29,
        },
    ),
    // The pin's snapshot writes failed from view 44 on (a directory at
    // consensus_state.json.tmp); it kept voting and journalling to lvv 48,
    // durable lock QC(48), then SIGKILL. The pin restarts at 44, below its
    // own lock; 1.5b re-verifies QC(48) (H2-v4, the cell's genesis) and
    // restarts at 49.
    (
        "ahead",
        Expected {
            snapshot_view: 44,
            watermarks: (48, 48, 45),
            lock_view: Some(48),
            committed_view: 43,
            entry_record: Some(("QC", 47)),
            entry_view: Some(48),
            pin_restart_view: 44,
            am48_restart_view: 49,
        },
    ),
];

/// The H2-v4 chain identity of the cell genesis a case was captured on, when
/// 1.5b re-verifies a certificate of the case (`ahead` only; the others need
/// no re-verification). Public data: chain id and genesis block hash, from the
/// NEW_BIN log of that cell run.
fn h2_v4_identity(case: &str) -> Option<n42_primitives::consensus::H2V4ChainIdentity> {
    (case == "ahead").then(|| n42_primitives::consensus::H2V4ChainIdentity {
        chain_id: 4386,
        genesis_hash: "0xf252a7550e06d7813b6844555d4224c335e8383324e8d6da265a92243d2a9af1"
            .parse()
            .unwrap(),
    })
}
