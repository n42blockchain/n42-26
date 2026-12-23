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

## Import results (r3.1)

`n42_26_import_results_r3_*.json` record n42-26's IMPORT outcome on every r3.1 vector, in the
format of gov5's `docs/P1_INCLUDABILITY_R3_RESULTS.json` (`n42Import` instead of `gov5Import`),
written by `crates/n42-node/tests/profile1_import_vectors.rs` (`P1_IMPORT_ALL=1
P1_IMPORT_OUT=...`):

- `_pin_1e35881`: the pin, 9 outcomes differ from gov5's import;
- `_branch`: this branch (main with #100, #101 and the final rule), 1 differs
  (`refuse_balance_value_overflow`, fixed by `fix/upfront-cost-overflow`);
- `_branch_with_costovf`: this branch with `fix/upfront-cost-overflow` 0950478 merged locally
  (not on this branch), 0 differ.

## Round 4

`p1_includability_vectors_r4.json` is a byte-exact copy of the same path at n42-rs main
`eb88389d2`. Schema `n42-p1-includability-vectors-4`, 171 vectors: r3.1's 169 unchanged plus two
open ones (vote: 36 accept, 133 refuse, 2 open; import: 47 accept, 122 refuse, 2 open). Each
vector also carries `import.result`, the expected IMPORT outcome (no id), which binds beside the
vote `expected`; an `open` vector binds nothing.

```text
sha256 e8f60b12b54a06c5e65dbfb99de5b2ec95b4d6a31a9948c48a9f6ed4c9e972fa  p1_includability_vectors_r4.json
```

The import harness compares each vector's import with its `import.result`. r3 and its result
files are unchanged. Since round 5 the tests read r5 (below).

`n42_26_import_results_r4_pin_2d323a1.json` (schema `n42-26-p1-includability-import-results-2`,
adds `expectedImport` and, for the open vectors, the post-state balances and roots): import
169 of 169 agree, 2 open. See `docs/devlog-235-p1-vectors-r4-20261203.md`.

## Round 5

`p1_includability_vectors_r5.json` is a byte-exact copy of the same path at n42-rs main
`a2c18b286`. Schema `n42-p1-includability-vectors-5`, 171 vectors (vote: 38 accept, 133 refuse;
import: 49 accept, 122 refuse). r4's two open vectors are now `accept_transfer_to_max_balance` and
`accept_reward_to_max_balance` (accept / accept: a balance credit saturates at 2^256 - 1, draft
section 2.2). Each carries `expectedPostStateRoot`, the QMDB root of the whole post-state as a
fresh forest. The other 169 vectors are r4's, unchanged.

```text
sha256 1579105f5eb766b2b1b048e33cbddaeb7be6e25570d10b793df165824440fdcc  p1_includability_vectors_r5.json
```

The tests read r5:

- `tests/p1_includability_vectors.rs` (`r5_*`);
- `crates/n42-node/tests/profile1_includability_final.rs` (`r5_vectors_through_the_vote_path`);
- `crates/n42-node/tests/profile1_import_vectors.rs`. Its default file is r5.
  `saturation_vectors_post_state_root` asserts import, the saturated balance and
  `expectedPostStateRoot`.
  `all_vectors_through_the_import` asserts the `import.result` of all 171.

`n42_26_import_results_r5_pin_2d323a1.json` (results schema 3, which adds `expectedPostStateRoot`
and `postStateAgrees`): 171 of 171 agree. r4 and its result file are unchanged.
