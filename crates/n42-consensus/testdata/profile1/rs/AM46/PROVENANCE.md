# n42-rs AM46 vector (byte-exact copy)

AM46 (Profile 1 slot-anchored view timer), n42-rs commit 6c1926c70
(6c1926c701805e97af7c82a4a3e7652e096d9edd),
`crates/n42/h2-consensus/testdata/profile1/AM46/`. The ruled text is AM46 draft 3
(`/data/n42-build/proposals/am46-slot-anchored-timer-draft3.md`, sha256 96410c09…4275).
Copied on 2026-12-08 with `git show 6c1926c70:<path>` from the read-only n42-rs checkout. It replaces the
copy of 62a56f961 (sha256 f469f712…94c0) with one new rule note and one `unanchoredArms` row,
"entry-into-timed-out-view" (n42-52's ruling on AM46: entering a view this member already sent Timeout(v) in arms
`now + base_eff`, with `c` unchanged).

Copied: `vectors.json` and `SHA256SUMS`, unchanged. Not copied: rs's `README.md` and the generator
`gen_vectors.py` (both listed in `SHA256SUMS`, so `sha256sum -c` reports them missing here). Never
edit; `vectors.json` is checked by SHA-256 in `crates/n42-consensus/tests/profile1_am46.rs` and in the
engine tests in `crates/n42-consensus/src/protocol/state_machine.rs`.

| SHA-256 | File |
| --- | --- |
| `dc8b212599256d98e00266492a71af1add0102935229440203534fef921544ba` | `vectors.json` |
