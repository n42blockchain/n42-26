# gov5 profile-1 vector V7 (byte-exact copy)

Copied unchanged from gov5 main 08ecf671 (`internal/testdata/profile1/vectors/V7/`), the set
republished for AM34 without the `tcView = 2^64-1` row; byte-identical to
`/data/blockchain/wr-logs/qs-scratch/profile1/vectors/V7/` on 2026-11-27. Never edit; checked by
SHA-256 in `crates/n42-consensus/tests/profile1_v7.rs`.

Updated 2026-12-06 from gov5 `origin/fix/p1-timer-floor` e5f2115c (chain-94 timer ruling): the
second profile (V1 `genesis_8s.json`) reports the effective timers, `maxTimeoutMs` 96000 -> 120000
(`max_eff = max(max, 5 * base_eff)`); README.md's `profiles` row says so. Nothing else changed.

| SHA-256 | File |
| --- | --- |
| `74b20675866c3a2697b7518a6d68bd83577b9d8b50de1c75039d8a9df7c16757` | `leader_schedule.json` |
| `088e72c7f95967cd6769d852018a7c92ce30ea75c8d343de6649070358b2319a` | `README.md` |
