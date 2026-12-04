# devlog-235: Profile-1 includability vectors, round 4 (2026-12-03)

Branch `test/p1-vectors-r4`, base origin/main `2d323a1` (the testnet pin). Test and testdata only;
node behaviour is unchanged.

## Input

n42-rs main `eb88389d2`, `crates/n42/engine-types/testdata/p1_includability_vectors.json`, copied
byte-exact to `crates/n42-consensus-service/testdata/p1_includability/p1_includability_vectors_r4.json`
(sha256 `e8f60b12b54a06c5e65dbfb99de5b2ec95b4d6a31a9948c48a9f6ed4c9e972fa`). Schema
`n42-p1-includability-vectors-4`, 171 vectors. Vote `expected`: 36 accept, 133 refuse, 2 open.
New `import.result`: 47 accept, 122 refuse, 2 open. The 169 r3.1 vectors are unchanged apart from
`import`; the 11 vectors whose vote refuses but whose import accepts are the vote-only rules
(`chain_id` for a legacy transaction without one, `block_gas`, `authority_is_sender`,
`sender_code`, `balance`).

## Design

- The vote-side tests (`n42-consensus-service/tests/p1_includability_vectors.rs`,
  `n42-node/tests/profile1_includability_final.rs`) now pin r4 instead of r3 (r3 is a strict
  subset). Open vectors are counted and printed, not asserted.
- The import harness (`n42-node/tests/profile1_import_vectors.rs`) defaults to r4 and compares
  each vector's import against `import.result` (it falls back to `expected.result` for an older
  file). Results schema `n42-26-p1-includability-import-results-2` adds `expectedImport`,
  `agree` and the lists of differing and open vectors.
- Open vectors: the harness was extended to return, after a successful import, the post-state
  balance of every parent-state account at 2^256 - 1 (from the execution output; when the output
  does not carry the account, the block left it unchanged), the incremental QMDB root this node
  commits for the block (`compute_and_commit_own`, filed as the block's executed `stateRoot`),
  the header `stateRoot` the import validates (the parent's: deferred depth 1), and the QMDB
  root of the whole post-state built as a fresh forest (`gov5_qmdb_genesis_tree` over the
  genesis allocation plus the parent state plus the block's changes). The fresh-forest root is
  n42-rs's form (`p1_open_vectors.rs`, `qmdb_genesis_root`). Our V10 `standard_genesis.json`
  allocation equals rs's `genesis_8s.json` (5 accounts), so the two are comparable.

## Results (pin 2d323a1)

| Side | Agree | Differ | Open |
|------|-------|--------|------|
| Vote, this crate's check (`r4_every_vector_by_outcome_and_check_set`) | 169 | 0 | 2 |
| Vote, node vote path (`r4_vectors_through_the_vote_path`) | 166 + 3 ruled | 0 | 2 |
| Import (`all_vectors_through_the_import`, one process per vector) | 169 | 0 | 2 |

The three ruled differences are `refuse_rewards_body_{amount,dropped,added}`. The outcome
agrees (refuse), but the wire decode names `rewards_root` where the vector names
`rewards_body`. The ruled id set {rewards_body, rewards_root} is accepted for these three.
Per-vector import results: `n42_26_import_results_r4_pin_2d323a1.json`. Each open vector's vote
on both vote paths is accept (no refusal).

Open vectors, import through `BasicEngineValidator::validate_block_with_state` with the QMDB
strategy:

| Vector | Import | Credited post balance | Fresh-forest root (= rs) | Incremental QMDB root (executed stateRoot) |
|--------|--------|-----------------------|---------------------------|--------------------------------------------|
| `open_transfer_to_max_balance` | accept | bob 2^256 - 1 (saturated) | `0xa41e7cb6d488de49532860192ed1d2b1591a8ce7155c3b10eac871ade592f3d7` | `0x858e3d585e3e67ad6ae63b29d4f5bf0ac160000f4762360f1e062e00abd6fa9d` |
| `open_reward_to_max_balance` | accept | coinbase 2^256 - 1 (saturated; not in the output, unchanged) | `0xee358ccc911bd456207300929bb105d5bbfe9d528bf12121e45820255d10cc4f` | `0xfb2d023059d1858dff3f5bc8952c313f7a07df38ec6a4f9967a9d733d6b0f73e` |

The header `stateRoot` validated in both is the parent's executed root,
`0x6730573887c3338abbff7e21029a7edbe65e0c7af904949c61ae36869afe794a`. The fresh-forest roots
equal n42-rs's. The incremental roots differ from them only because QMDB's leaf log depends on
history. They start from the fresh genesis forests `0xa99b36a5…867d` and `0x72685c73…8f6f`.

## Next

The open vectors stay unruled. If the owners rule a wrap (gov5's `uint256.Add`), the vendored
evm2's saturating credit (`apply_balance_increments`, the transfer path) would need to change.
That is not done on this branch.

## Round 5 (n42-rs main a2c18b286)

### Input

The vector file is `p1_includability_vectors_r5.json`, sha256
`1579105f5eb766b2b1b048e33cbddaeb7be6e25570d10b793df165824440fdcc`, schema
`n42-p1-includability-vectors-5`, 171 vectors.

- Vote `expected`: 38 accept, 133 refuse.
- `import.result`: 49 accept, 122 refuse. 11 vectors refuse at the vote and accept at import.
- Draft section 2.2 (normative, coordinator ruling): a balance credit that would pass 2^256 - 1
  saturates.
- r4's open vectors are renamed `accept_transfer_to_max_balance` and
  `accept_reward_to_max_balance`. Both are accept / accept, each with `expectedPostStateRoot`.
  Their blocks and parent states are r4's.
- The other 169 vectors are byte-identical to r4's.

### Changes

- Both vote-side tests pin r5 (`r5_every_vector_by_outcome_and_check_set`,
  `r5_vectors_through_the_vote_path`). Their open-vector handling is removed; every vector binds.
- Import harness:
  - It defaults to r5. A vector with `expectedPostStateRoot` reports its post state as r4's open
    vectors did.
  - New test `saturation_vectors_post_state_root` runs even without `P1_IMPORT_ALL`. For each such
    vector it asserts import accept, a fresh-forest post-state root equal to
    `expectedPostStateRoot`, and every credited account at 2^256 - 1.
  - `all_vectors_through_the_import` counts a post-state mismatch as a disagreement.
  - Results schema `-3` adds `expectedPostStateRoot`, `postStateAgrees` and `postStateDiffers`.
- r3 and r4, and their result files, are unchanged.

### Results (pin 2d323a1)

| Side | Agree | Differ |
|------|-------|--------|
| Vote, this crate's check | 171 of 171 | 0 |
| Vote, node vote path | 168 + 3 ruled `rewards_body` | 0 |
| Import outcome | 171 of 171 | 0 |
| Saturation post state (root and balance) | 2 of 2 | 0 |

| Vector | Credited post balance | Fresh-forest root = `expectedPostStateRoot` |
|--------|-----------------------|---------------------------------------------|
| `accept_transfer_to_max_balance` | bob 2^256 - 1 | `0xa41e7cb6d488de49532860192ed1d2b1591a8ce7155c3b10eac871ade592f3d7` |
| `accept_reward_to_max_balance` | coinbase 2^256 - 1 | `0xee358ccc911bd456207300929bb105d5bbfe9d528bf12121e45820255d10cc4f` |

The incremental roots and the header roots are as in round 4. Per-vector results:
`n42_26_import_results_r5_pin_2d323a1.json`.

n42-26 already saturates through the vendored evm2: `State::transfer` on the transfer path (`src/evm/state/mod.rs:743`),
`apply_balance_increments` for the reward withdrawal (`src/block/ethereum/execution.rs:629`). Section 2.2 therefore needs no node change.
gov5 wraps today and moves to saturation at its next pin.
