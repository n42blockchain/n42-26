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

## Round 3

`p1_includability_vectors_r3.json` is a byte-exact copy of the same path at n42-rs main
`b24284521e05125e05aee603a792307692a3960e` (draft r3.1; it replaces r2 and r3, which are not kept
here). Schema `n42-p1-includability-vectors-3`, 169 vectors (36 accept, 133 refuse). Each vector carries a
full Profile-1 `header` (with `rlp` and `hash`), its `parent` (hash, number, timestamp, gas, base
fee, `committeeLink` and `executed`: this node's execution of the parent), the `body`, the
`votedBlockHash`, `maxBlockBytes` and `parentState`. In the body:

- `transactions` holds raw EIP-2718 hex, or is null with a `transactionTemplate` (fields, `from`,
  `count`, `nonceStart`; the 22,858-transaction vector) that the tests expand and check against
  `first` / `last`;
- `verifiers` holds raw RLP items;
- `zkproof` is null when absent and a hex string (`"0x"` = the explicit empty encoding) when
  present.

`expected.check` is the SET of violated ids (a string or an array). A refusal agrees when the
outcome matches and its id is in the set.

```text
sha256 d2e54aa6564db85e8fc3f8e2c0d8361f85072eb988945577c25425df09ce7eac  p1_includability_vectors_r3.json
```

Run by `tests/p1_includability_vectors.rs` (`r3_*`: this crate's stage-H and per-transaction
checks) and by `crates/n42-node/tests/profile1_includability_final.rs`
(`r3_vectors_through_the_vote_path`: the wire decode, the header gate's form and link checks and
the node's `DeferredChecker`). r1 stays as it was.
