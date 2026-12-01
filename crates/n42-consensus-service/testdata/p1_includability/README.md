# Profile-1 includability vectors

`p1_includability_vectors.json` is a byte-exact copy of n42-rs
`crates/n42/engine-types/testdata/p1_includability_vectors.json` at n42-rs main
`7bc2caf0c80abe3974c05f682339e154d9e820b6` (branch `docs/p1-includability-draft`, the rule of
`docs/P1_INCLUDABILITY_DRAFT.md`). Schema `n42-p1-includability-vectors-1`, 74 vectors.

```text
sha256 33f7bec5ecc86989cce3cc5875e66993cb3d815bd3487b5bf12299a5391229ec  p1_includability_vectors.json
```

Run by `tests/p1_includability_vectors.rs` (this crate's check) and by
`crates/n42-node/tests/profile1_includability_final.rs` (the node's `DeferredChecker`). Both
assert the sha256 above before reading the file.
