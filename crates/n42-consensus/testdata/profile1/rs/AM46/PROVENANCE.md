# n42-rs AM46 / AM46a vector (byte-exact copy)

AM46 (Profile 1 slot-anchored view timer) with amendment AM46a (the anchor only guarantees a margin), n42-rs
commit 2b1301613, `crates/n42/h2-consensus/testdata/profile1/AM46/`. The ruled text is "Amendment AM46a" in
n42-rs `docs/MIXED_PRODUCTION_STANDARD.md` at that commit (ruled by n42-52 on 2026-12-09 on n42-rs's draft 1,
`/data/n42-build/mxam46/AM46-AMENDMENT-DRAFT.md`); AM46 itself is draft 3
(`/data/n42-build/proposals/am46-slot-anchored-timer-draft3.md`, sha256 96410c09…4275).
Copied on 2026-12-09 with `git show 2b1301613:<path>` from the read-only n42-rs checkout. It replaces the copy
of 7326895c9 (sha256 dce13f65…8aa3):

- AM46's values are unchanged (`deadlineMs` on the 17 anchor rows, `derivation`, `restart`, `unanchoredArms`);
- the 17 anchor rows gain `am46aMarginMs`, `am46aDeadlineMs` and `am46aTerm`;
- the new section `am46a` has 75 rows (five shapes: G12, G6, a non-integral ceil at I = 7001, `base < I / 2`,
  `I = 0`; three entries: after a commit at a slot start, by TC in mid-slot, inside δ before a boundary; back-off
  counts 0, 3, 6, 9, 12) and 15 restart rows. `term` names the side of the `max` that gives the deadline.

This build arms AM46a's values. AM46's `deadlineMs` stays in the file as the contrast column and is checked as
`anchor + timeout(c)`.

Earlier copies: 7326895c9 added anchor row 17 (ruling M1) and the sixth `unanchoredArms` row (gap 2) over
6c1926c70, which added "entry-into-timed-out-view" over 62a56f961.

Copied: `vectors.json` and `SHA256SUMS`, unchanged. Not copied: rs's `README.md` and the generator
`gen_vectors.py` (both listed in `SHA256SUMS`, so `sha256sum -c` reports them missing here). Never
edit; `vectors.json` is checked by SHA-256 in `crates/n42-consensus/tests/profile1_am46.rs` and in the
engine tests in `crates/n42-consensus/src/protocol/state_machine.rs`.

| SHA-256 | File |
| --- | --- |
| `a5c49ed582b0d98cefdd5c11a679050bc3894e17d30556b9d9fd2e9e7a64d8ad` | `vectors.json` |
