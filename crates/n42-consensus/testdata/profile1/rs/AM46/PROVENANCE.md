# n42-rs AM46 vector (byte-exact copy)

AM46 (Profile 1 slot-anchored view timer), n42-rs commit 7326895c9
(7326895c9f40a2c519b77c5101a51e1908d97384),
`crates/n42/h2-consensus/testdata/profile1/AM46/`. The ruled text is AM46 draft 3
(`/data/n42-build/proposals/am46-slot-anchored-timer-draft3.md`, sha256 96410c09…4275).
Copied on 2026-12-09 with `git show 7326895c9:<path>` from the read-only n42-rs checkout. It replaces the
copy of 6c1926c70 (sha256 dc8b2125…44ba) with two rows for n42-52's rulings on AM46:

- anchor row 17, "view-1-fresh-genesis-parent-is-genesis" (ruling M1: view 1 on a fresh genesis is anchored by the
  same rule, P = G, sP = 0);
- a sixth `unanchoredArms` row, "entry-by-f+1-timeouts-own-timeout-signed" (gap 2: entering v through f+1 Timeouts
  and signing its own Timeout(v) arms `now + base_eff`).

The earlier copy, 6c1926c70, added the row "entry-into-timed-out-view" over 62a56f961.

Copied: `vectors.json` and `SHA256SUMS`, unchanged. Not copied: rs's `README.md` and the generator
`gen_vectors.py` (both listed in `SHA256SUMS`, so `sha256sum -c` reports them missing here). Never
edit; `vectors.json` is checked by SHA-256 in `crates/n42-consensus/tests/profile1_am46.rs` and in the
engine tests in `crates/n42-consensus/src/protocol/state_machine.rs`.

| SHA-256 | File |
| --- | --- |
| `dce13f65b077e7243162de7fd05a850288181067f10282b78bdd11a1076d8aa3` | `vectors.json` |
