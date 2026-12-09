# n42-rs AM46 / AM46a vector (byte-exact copy)

AM46 (Profile 1 slot-anchored view timer) with amendment AM46a (the anchor only guarantees a margin), n42-rs
commit 8e6616f2e, `crates/n42/h2-consensus/testdata/profile1/AM46/`. The ruled text is "Amendment AM46a" in
n42-rs `docs/MIXED_PRODUCTION_STANDARD.md` (ruled by n42-52 on 2026-12-09 on n42-rs's draft 1,
`/data/n42-build/mxam46/AM46-AMENDMENT-DRAFT.md`); AM46 itself is draft 3
(`/data/n42-build/proposals/am46-slot-anchored-timer-draft3.md`, sha256 96410c09…4275).
Copied on 2026-12-09 with `git show 8e6616f2e:<path>` from the read-only n42-rs checkout. It replaces the copy
of 2b1301613 (sha256 a5c49ed5…d8ad). The file now carries AM46a's values only; AM46's own deadlines, kept in
2b1301613 as a contrast column, are gone:

- `deadlineMs` is removed from the 17 anchor rows (`am46aMarginMs`, `am46aDeadlineMs`, `am46aTerm` stay);
- the top-level `restart` section (4 rows, AM46's `anchor + base_eff`) is removed; the restart arm is
  `am46a.restart` (15 rows);
- `am46DeadlineMs` is removed from `am46a.rows` (75) and `am46a.restart` (15);
- `anchoredWouldBeMs` of the six `unanchoredArms` rows is now AM46a's anchored deadline at the same instant and
  `c` (it was AM46's `anchor + timeout(c)`);
- every other value is unchanged.

Where the tests still bound a deadline by AM46's (`deadline <= anchor + timeout(c)`), they compute that bound
from the row's `anchorMs` and `timeoutMs`.

Earlier copies: 2b1301613 added AM46a's fields and the section `am46a` over 7326895c9 (sha256 dce13f65…8aa3),
which added anchor row 17 (ruling M1) and the sixth `unanchoredArms` row (gap 2) over 6c1926c70, which added
"entry-into-timed-out-view" over 62a56f961.

Copied: `vectors.json` and `SHA256SUMS`, unchanged. Not copied: rs's `README.md` and the generator
`gen_vectors.py` (both listed in `SHA256SUMS`, so `sha256sum -c` reports them missing here). Never
edit; `vectors.json` is checked by SHA-256 in `crates/n42-consensus/tests/profile1_am46.rs` and in the
engine tests in `crates/n42-consensus/src/protocol/state_machine.rs`.

| SHA-256 | File |
| --- | --- |
| `fd01b8b19d32e3330998273a36e96b36b25285fbc71899c49641c5da58fe1958` | `vectors.json` |
