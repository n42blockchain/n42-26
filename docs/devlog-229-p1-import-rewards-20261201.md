# devlog-229: Profile-1 block import checks the rewards (B6) (2026-12-01)

## 1. Why

On Profile 1 a block's withdrawals are gov5's rewards: `devBlockReward` to the coinbase and to
`devFaucetAddress` (A8), committed in `withdrawalsRoot` as a flat keccak of the `rlp([address,
amount])` items (B6). gov5's import executes `Finalize` and requires
`hash(executed rewards) == hash(body rewards) == header.withdrawalsRoot`
(`internal/profile1_rewards.go` `checkProfile1Rewards`). n42-26 only bound the body to the header,
so a leader could seal a block paying any rewards: n42-26 imported it, gov5 refused it, and the
chain split. The coordinator classed it as a chain-split risk.

## 2. What the v1.3.1 pin (1e35881) checks at import

`adapter.rs`, `profile1_header.rs`, `gov5_rewards.rs`, `engine_validator.rs`, `replay_import.rs` and
`sinks/mod.rs` are identical at 1e35881 and at origin/main 0efeae4, so the lines hold for both.

| Property | At import? | Where |
|---|---|---|
| withdrawals present / absent | yes (generic) | P1 header has `withdrawalsRoot` (24-element decode). Shanghai at 0: the payload must carry withdrawals (reth `payload/validator/src/shanghai.rs:13`), and reth `validate_shanghai_withdrawals` (`consensus/common/src/validation.rs:58`) refuses a body without them, reached from `adapter.rs:557`. An absent body with a non-`keccak("")` root is refused by `normalize_gov5_rewards` (`adapter.rs:171-182`). |
| withdrawalsRoot = root of the body's withdrawals | yes, over (address, amount) only | Payload path: `bind_profile1_header` sets the root to `gov5_native_rewards_root` of the body (`engine_validator.rs:326-332`) and accepts only if the 24-element hash matches (`:337`). Block path: `normalize_gov5_rewards` (`adapter.rs:162-168`) from `validate_body_against_header` (`:462`) and `validate_block_pre_execution_with_tx_root` (`:551`). Gossip: `decode_gov5_block_body` (`n42-network/src/gov5_block.rs:1055-1062`). |
| recipients | **no** | Nothing compares them with this node's rewards. The only comparison is a test, `profile1_header.rs:1612` (`v1_withdrawals_roots_are_the_dev_rewards`); the module doc (`:7-9`, `:1186`) leaves B6 to "execution". |
| amounts | **no** | Same. Execution credits whatever the body says (`n42-execution/src/evm_config.rs:274-277` passes the body withdrawals; vendored evm2 `block/ethereum/execution.rs:595-597` adds `amount_wei()` per address). The deferred state root (A10) is compared with this node's own execution of the same body, so it agrees. |
| count | **no** | Same. |
| order | **no** | Same (the root is order-sensitive but commits whatever the leader listed). |
| `index`, `validator_index` | **no, and not committed** | gov5 rewards have neither field; the gov5 root covers (address, amount) only, and `normalize_gov5_rewards` replaces the header root with the Ethereum root of the body itself (`adapter.rs:169`), so reth's body check is a tautology for them. Execution ignores them. Over the gov5 wire they are rebuilt as position / 0 (`gov5_rewards_to_withdrawals`, `gov5_rewards.rs:55-80`); over the Engine API a payload may carry any values under the same block hash. |

Post-execution (`adapter.rs:341-384`) does not look at withdrawals.

## 3. Design

- One derivation. `gov5_dev_rewards(genesis, beneficiary)` moved from
  `n42-node/src/sinks/mod.rs` (`Gov5WithdrawalSource::from_genesis`) into
  `n42-consensus/src/gov5_rewards.rs`; `gov5_dev_reward_withdrawals` maps it to withdrawals
  (gwei, `index` = position, `validator_index` = 0). The producer (`Gov5WithdrawalSource`, used by
  `bin/n42-node/src/main.rs` for P1 and the native producer) now calls it, so builder and importer
  cannot drift. The pre-vote `rewards_root` check of `feat/p1-includability-final`
  (`el/deferred.rs check_binding`) uses `Gov5WithdrawalSource::from_genesis` and is unaffected.
- The rule. `check_profile1_reward_withdrawals(genesis, beneficiary, body withdrawals)`: the body's
  withdrawals must equal that list exactly. Together with the existing body-vs-header root binding
  this is gov5's `hash(executed) == hash(body) == withdrawalsRoot`; list equality also pins the two
  EIP-4895 fields gov5 rewards do not have.
- The hook. `N42Consensus::check_profile1_rewards` runs first in `validate_block_pre_execution_with_tx_root`
  (the engine tree's `newPayload`/insert path, the body downloader, file import) and in
  `validate_body_against_header` (p2p full-block fetch). The block's coinbase is in the header and the
  reward config in the chain spec's genesis, so nothing else is needed. It is gated by
  `is_profile1_header` (genesis declares `n42Profile` and the header carries `slotNumber`): non-P1
  chains, including live gov5 H2 history, are untouched (`rewards_rule_is_profile1_only`).
- Refusal: `ConsensusError::other("profile 1 (B6): block N withdrawals are not this node's rewards: ...")`,
  a consensus error, so the engine marks the block invalid.
- Alternatives: comparing only the gov5 flat hash (exactly gov5's check) would leave `index` /
  `validator_index` free under one block hash; comparing in post-execution would execute the block
  first. Exact list equality before execution is stricter on those two fields only, and gov5 blocks
  never carry anything else there (its wire form has no such fields; n42-26 rebuilds them as
  position / 0).

## 4. gov5 reference vectors

gov5 published its derivation (`docs/P1_REWARD_DERIVATION.md`) and 16 vectors on branch
`test/p1-reward-vectors` at `4fadc0a89a6c36daac0b26f14c358146be7507d4` (file from `7b7f762f`).
Copied byte for byte to `crates/n42-consensus/testdata/profile1/gov5/rewards/p1_reward_vectors.json`,
sha256 `da66fe512e43009d6646bec6c062f8bcee1b7d90285e412a5f5021ce3a5388c8` (README beside it).

`adapter::tests::gov5_p1_reward_vectors_match_derivation_and_import_check` pins the sha, builds the
P1 chain spec for each of the four configs (V1 `genesis_8s.json` with the config's `devBlockReward`
and faucet), and for every vector checks: the derived list (address, wei amount, `amountBytes`
minimal big-endian, index), each item's RLP (keccak of the item equals our one-item root), the
preimage, the flat root (ours and `keccak(preimage)`), the gwei amount, then the import check:
accepts the list, refuses absent, a zero-amount entry added, amount +1 gwei (-1 at the max), amount
-1 gwei, recipient changed, entry dropped, entry added, empty, order swapped (when the two addresses
differ), withdrawal index, validator index; for the zero-reward configs, any entry. It also checks
the genesis header carries the Ethereum empty trie root.

Result: all 16 vectors agree with n42-26 - no differences. In particular coinbase == faucet gives two
entries; `"0"` gives an empty list (`keccak("")` root); no dependence on number, epoch or time; max
`(2^64-1)` gwei fits. Representation notes: n42-26 carries amounts in gwei (exact for every valid P1
config); a "+1 wei" mutation cannot be expressed as a withdrawal at all; an absent withdrawals list
is refused even when no reward is due (reth's Shanghai rule refuses it too; gov5 bodies always carry
the list).

## 5. Import-path tests

`crates/n42-node/tests/profile1_import.rs`,
`profile1_block_import_refuses_withdrawals_that_are_not_the_rewards`: a leader builds, executes and
seals block 1 on the V1 genesis over the withdrawals it chose (`produce` gained a `tamper`
argument), so the header commits them and the payload binds to its hash; the block then goes
through reth's `BasicEngineValidator::validate_block_with_state` with N42's consensus, engine
validator and QMDB state-root strategy. Cases: wrong amount (coinbase, faucet), wrong recipient,
extra entry, missing entry, swapped order, empty list, wrong withdrawal index, wrong validator index -
each refused with `profile 1 (B6)`; the correct block imports (control, run last because the two
index cases share its hash).

## 6. Mutation

With `check_profile1_rewards` returning `Ok(())` at once:

- Import path (`profile1_import.rs`): the test fails; all nine bad blocks import - wrong amount,
  wrong faucet amount, wrong recipient, extra entry, missing entry, swapped order, empty list, wrong
  withdrawal index, wrong validator index. No other rule refuses any of them, which confirms the
  gap at the pin. The control still imports.
- Vectors (`gov5_p1_reward_vectors_match_derivation_and_import_check`): the derivation half still
  passes, and all 158 mutations go through (16 vectors: 12 x 11 + 2 coinbase-is-faucet x 10 + 2
  zero-reward x 3).
- `rewards_rule_is_profile1_only` passes either way, as expected.

Both tests collect every failing case before asserting, so the mutation run lists them all.

## 7. Status and next

- [x] pin analysis, [x] import check, [x] engine-path tests, [x] gov5 vectors, [x] mutation.
- Not pushed. Next: carry the same check into the v1.3.x line if a backport is wanted, and drop the
  separate pre-vote `rewards_root` computation in favour of `gov5_dev_reward_withdrawals` once
  `feat/p1-includability-final` lands.
