// What each pin-675a9448 fixture restores through this tree (included by
// tests/am48_pin_fixture.rs). Values read from the fixtures, which the
// AM48 step-3 mini-cell captured on 2026-12-09.
struct Expected {
    snapshot_view: u64,
    /// (lvv, lcvv, tv) from vote_log.bin.
    watermarks: (u64, u64, u64),
    lock_view: Option<u64>,
    committed_view: u64,
    entry_view: Option<u64>,
    /// TODO(AM48 step 3): the restart view main computes today (snapshot view).
    main_restart_view: u64,
    /// The AM48 1.5b restart view step 3 must produce.
    am48_restart_view: u64,
}

const EXPECTED: [(&str, Expected); 3] = [
    // SIGTERM: the snapshot is already one view above every watermark.
    (
        "term",
        Expected {
            snapshot_view: 13,
            watermarks: (12, 12, 2),
            lock_view: Some(12),
            committed_view: 12,
            entry_view: Some(12),
            main_restart_view: 13,
            am48_restart_view: 13,
        },
    ),
    // SIGKILL: the entry journal lags (13); the snapshot view (21) is above
    // the watermarks (20).
    (
        "kill",
        Expected {
            snapshot_view: 21,
            watermarks: (20, 20, 2),
            lock_view: Some(20),
            committed_view: 20,
            entry_view: Some(13),
            main_restart_view: 21,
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
            entry_view: Some(15),
            main_restart_view: 29,
            am48_restart_view: 29,
        },
    ),
];
