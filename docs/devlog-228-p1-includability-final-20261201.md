# devlog-228: Profile-1 includability, the final rule (2026-12-01)

Branch `feat/p1-includability-final` (from origin/main `da6e38d`). The rule is n42-rs
`docs/P1_INCLUDABILITY_DRAFT.md` at n42-rs main `7bc2caf0c`: the rule content is final (n42-90,
2026-12-01), and the ids and evaluation order are the draft's. The coordinator also ruled three points
ahead of a schema bump:

- a legacy transaction without a chain id is refused under `chain_id`;
- an authorization recovers iff its y-parity is 0 or 1, `0 < r < n`, `0 < s <= n/2`, and recovery succeeds;
- sums are computed without wrapping.

The coordinator added two further requirements to this branch:

- the "already executed" shortcut is removed;
- a header/body binding stage (`tx_root`, `rewards_root`) runs before the per-transaction stages.

This branch does not touch the Round-1 backstop of PR #99 (`fix/deferred-check-retry`).

## 1. Design

**Ids.**
- `deferred_check::CheckId` holds the draft's 17 ids in the draft's order, preceded by three binding ids
  (`tx_root`, `rewards_root`, `block_size`). `as_str` returns the draft string.
- A `Refusal { id, index, message }` displays as `"<id>: <message>"`.
- `DeferredCheck::Refused(String)` keeps its shape: its text starts with the id, and
  `DeferredCheck::check_id()` reads the id back. This keeps the orchestrator and PR #99's vote code
  untouched. A carried-field refusal (`"carried state_root ..."`) has no rule id; it belongs to the AM19
  carried-field check, not to includability.

**Stages** (`crates/n42-consensus-service/src/deferred_check.rs`):
- `deferred_tx_plan` runs stages 0 to 3 (`:608`):
  - stage 0 (`check_envelope` `:502`) and stage 1 (`check_alone` `:536`) each run over the whole block by
    index;
  - then `block_gas` as a u128 sum (`:630`), then `authority_is_sender` against the set of all senders
    (`:641`).
- `check_sender_states` (`:700`) runs stage 4 by index (`sender_code` at a sender's first transaction, then
  `nonce`) and then stage 5 (`balance` per sender, in first-appearance order, against the parent balance
  only).
- `check_block` (`:757`) runs both.
- A transaction that does not decode stays in the list as `Err`. This keeps the order exact: a chain-id
  error at index 0 outranks a decode error at index 1.
- The node does not recover the sender of a transaction that stage 0 refuses by type or chain id
  (`envelope_refused`).

**No wrap.**
- Intrinsic gas uses checked arithmetic (gov5's access-list `wrapping_add` is gone). An overflow is
  refused as `intrinsic_gas`; the floor is likewise `floor_gas`.
- The worst-case cost is a checked U256 sum. Beyond 2^256 it is refused as `balance`.
- Block gas is a u128 sum.

**Authorities.**
- `recover_authority` (`:409`) applies the ruled bounds explicitly, then recovers with alloy.
- evm2's executor applies the same bounds (`vendor/.../src/ethereum/lazy_eip7702.rs:275-284`: y-parity
  through `signature()`, `s <= n/2`, and the provider rejecting a zero or out-of-range `r`/`s`).
- A tuple that does not recover is left out of `PlanTx::authorities`.

**Fork set.**
- The rule models Profile 1's fork set: every fork, plus Amsterdam's execution set from genesis.
- `DeferredChecker` returns `Retry` when `intrinsic_rules(..) != IntrinsicRules::ALL`
  (`el/deferred.rs:280`), and the builder filter is off in that case (`native_payload.rs`).
- On a real P1 genesis this never happens, because `amsterdamTime` is 0.

**Builder.** `IncludabilityFilter::admit` (`:815`) applies the same rule one candidate at a time:
- stages 0 and 1 on the candidate;
- the block-gas sum;
- `authority_is_sender` (the candidate's sender is an authority already in the block; one of its
  authorities is a sender in the block or is the candidate's own sender);
- `sender_code`, `nonce`, and `balance` against the parent balance.

A refused candidate leaves no trace.

**Binding stage** (`el/deferred.rs` `check_binding` `:381`). It runs after the carried-field check and
before stage 0:
- **`tx_root`:** the ordered trie of the payload's raw envelopes must equal the admitted header's
  `transactionsRoot`. The header was admitted under the voted hash (keccak of its encoding), so this binds
  the checked body to the voted block.
  - The raw-envelope root equals import's root (`calculate_transaction_root` over the decoded envelopes);
    a test asserts it.
- **`rewards_root`:** three roots must be equal:
  - the header's `withdrawalsRoot`;
  - the gov5 rewards root of this node's rewards for the block (`Gov5WithdrawalSource::from_genesis(genesis,
    header.beneficiary)`, the source the leader's builder uses, `bin/n42-node/src/main.rs:4861`);
  - the rewards root of the payload's withdrawals. Import binds the header to the payload's withdrawals
    (`engine_validator.rs:318-337`); a V1 payload counts as no withdrawals, as import does.
- **`block_size`:** the RLP length of the block that import builds must be within `hotstuff.maxBlockBytes`
  (`n42_chainspec::profile1::profile1_config()`, the same installed config import reads,
  `crates/n42-consensus/src/adapter.rs:519-532`).
  - The length is computed from the raw envelopes without decoding (`el::block_rlp_length`, `:50`). Typed
    envelopes are wrapped as RLP strings; legacy ones are already lists.
  - A test asserts the length equals `Block::rlp_length` for a typed block and for a mixed legacy/typed
    block.

**The "already executed" shortcut is removed** (`el/deferred.rs:231`). The old code returned `Checked` as
soon as the block's own result was filed, copying gov5's skip. gov5 skips because its check reads the latest
state, where the block's own nonces already appear used. n42-26's check never reads the latest state:
- it opens the parent's post-state by the parent's hash (`open(parent)`);
- in the node that is `state_by_block_hash`, then `executed_state_by_block_hash`
  (`bin/n42-node/src/main.rs:597-613`).

So the block's own import does not change what the rule reads, and the rule now runs in either arrival
order.

Parent state after the block is executed:
- Right after a block's import, its parent is either in reth's in-memory tree or is the persisted tip or an
  older block. reth serves both: a historical provider over the database, or an in-memory overlay.
- If the provider cannot open it (for example, pruned history), the check returns `Retry`, never
  `Checked`.
- On main, `Retry` leaves Round 1 to the import (`orchestrator/mod.rs:4424-4427`). In the
  import-before-check order with an unopenable parent state, the rule then does not gate the vote.
- PR #99 (Round 1 needs the check's `Checked` and a Valid import) closes that. It is noted here rather than
  changed here.
- On main, a Round-1 vote already sent on a Valid import before the check's refusal arrives is likewise a
  PR #99 matter.

## 2. Vectors

`crates/n42-consensus-service/testdata/p1_includability/p1_includability_vectors.json` is a byte-exact
copy of n42-rs `7bc2caf0c`. Its sha256 is `33f7bec5ecc86989cce3cc5875e66993cb3d815bd3487b5bf12299a5391229ec`
(recorded in the README next to the file, and asserted by both tests).

- `crates/n42-consensus-service/tests/p1_includability_vectors.rs` runs this crate's check: decode,
  `envelope_refused`, recovery, `plan_tx`, `check_block`. Result: **74 of 74 agree by outcome and check
  id**. The informative index agrees on all 74 too (the test prints any index difference; it printed none).
- `crates/n42-node/tests/profile1_includability_final.rs` `vectors_through_the_node_check` runs the node's
  real `DeferredChecker::check`. Each vector becomes a proposal whose admitted header commits to the
  vector's transactions and to the chain's rewards; the provider holds the vector's parent state, and the
  header carries the vector's base fee. Result: **74 of 74 agree by outcome and id**.
- Mismatches: none.

Points the vectors do not cover:
- **The draft lists "y-parity not 0/1" under `signature`.** In n42-26 such a transaction does not decode,
  so it reports `tx_decode`. This is not in schema 1:
  - alloy decodes a typed transaction's y-parity as an RLP bool;
  - a legacy `v` outside {27, 28, >= 35} fails EIP-155 normalisation at decode.

  rs decodes with the same alloy crates, so it probably agrees. gov5 should say. **Proposal for the
  schema bump:** a vector with y-parity 2, expecting `tx_decode`, or the draft should move that case to
  `tx_decode`.
- `r = 0`, `r >= n` and `s = 0` decode and fail recovery, so they report `signature`, as the draft says.

## 3. Gas numbers, re-derived from evm2 and executed

Every number is evm2's at `SpecId::AMSTERDAM` (`vendor/dependency-repairs/evm2-66687c18`, read only). N42's
executor uses evm2's stock version (`N42EvmFactory::version` defers to reth's factory,
`crates/n42-execution/src/evm_factory.rs:96-98`; `raise_to_amsterdam`, `evm_config.rs:183-205`). The fast
path calls the stock `prepare` (`fast_transfer.rs:110,135,155`), so it adds no new transaction rule.

| Number | Value | evm2 source |
|---|---|---|
| base | 12,000 | `TxBaseStipend: EIP2780_TX_BASE_COST` `version/mod.rs:944`; `interpreter/gas.rs:125` |
| to another account | 3,000 = 100 + 2,900 | `eip2780_base_to_value_gas` `ethereum/mod.rs:961-977`: `WarmStorageReadCost` (`gas.rs:50`) + `cold_account_additional_cost` (`version/mod.rs:901`, `gas.rs:62,92`) |
| value | 6,000 | `TxValueCost: EIP2780_TX_VALUE_COST` `version/mod.rs:945`; `gas.rs:132` |
| creation | 12,000 | `TxCreateAccessCost: EIP8038_CREATE_ACCESS` `version/mod.rs:946`; `gas.rs:81` (9,000 + 3,000) |
| calldata | 4 per zero byte, 16 per non-zero byte | `TxTokenCost: STANDARD_TOKEN_COST` (4) `version/mod.rs:623`, `gas.rs:32`; non-zero ×4 `version/mod.rs:713`, `gas.rs:34`; `tx_calldata_tokens` `version/gas_params.rs:467` |
| initcode word | 2 per 32-byte word | `TxInitcodeCost: INITCODE_WORD_COST` `version/mod.rs:787`, `gas.rs:37`; applied `ethereum/mod.rs:930-932` |
| access-list address | 4,180 = 2,900 + 20·64 | `version/mod.rs:933`; `gas.rs:48,85` |
| access-list key | 4,048 = 2,000 + 32·64 | `version/mod.rs:934`; `gas.rs:48,89` |
| per authorization | 7,816 = 101·16 + 3,000 + 3,000 + 2·100 | `TxEip7702PerEmptyAccountCost: EIP8038_EIP7702_PER_AUTH_BASE_REGULAR` `version/mod.rs:939`; `gas.rs:102-119`; `eip7702_authorization_gas` `ethereum/eip7702.rs:218-221` |
| floor | EIP-2780 base (as above) + 64 per calldata byte (zero or not) + 64 per access-list byte | `intrinsic_and_floor_gas` `ethereum/mod.rs:904-951` (floor base = the EIP-2780 base, `:943`); `tx_floor_cost_with_base` `version/gas_params.rs:501-515`; 16 per token `version/mod.rs:864`, `gas.rs:36`; zero byte = 4 tokens `version/mod.rs:871`; access-list byte = 4 tokens `version/mod.rs:872`, `gas.rs:49`. The floor has no initcode words and no authorization cost |
| initcode cap | 131,072 | `MAX_INITCODE_SIZE_AMSTERDAM = 2·0x10000` `constants.rs:19-22`; `base_max_initcode_size` `version/mod.rs:132`; `validate_create_initcode` `ethereum/mod.rs:385-396` |
| execution cap | 2^24 = 16,777,216 on `max(intrinsic, floor)` | `base_tx_gas_limit_cap` = `MAX_TX_GAS_LIMIT_OSAKA` `version/mod.rs:124-126`; `tx_gas_caps` under EIP-8037 `:101-107`; `validate_execution_gas_limit_cap` `ethereum/mod.rs:347-364` |
| total cap | 2^32 − 1 on the gas limit | `constants.rs:27`, `validate_tx_gas_limit_cap` `ethereum/mod.rs:336-343` |

evm2's cap check fires only when `gasLimit > 2^24` and `max(intrinsic, floor) > 2^24`. Under the
intrinsic and floor checks that is the same as `max(intrinsic, floor) > 2^24`, the draft's form. The total
cap is subsumed by `block_gas`, since 480M < 2^32 − 1.

**Executed at the boundary** (`profile1_includability_final.rs`: `gas_boundaries_intrinsic`, `_floor`,
`_caps`). Each case runs at the needed gas, where the check gives Checked and import gives OK, and at needed
− 1, where the check refuses by the id below and import fails with evm2's own `required` number. All
passed:

| Case | Needed | Id | evm2 at needed − 1 |
|---|---|---|---|
| transfer | 21,000 | `intrinsic_gas` | intrinsic gas too low: required 21000 |
| call without value | 15,000 | `intrinsic_gas` | required 15000 |
| self-transfer | 12,000 | `intrinsic_gas` | required 12000 |
| access list (1 address, 1 key) | 29,228 | `intrinsic_gas` | required 29228 |
| one authorization | 22,816 | `intrinsic_gas` | required 22816 |
| 8 zero bytes plus an access list of 10 keys | 59,692 | `intrinsic_gas` | required 59692 |
| creation, 32 zero bytes plus 10 keys (one initcode word) | 68,790 | `intrinsic_gas` | required 68790 |
| creation, empty | 24,000 | `intrinsic_gas` | required 24000 |
| 256 non-zero bytes | 31,384 | `floor_gas` | gas limit below floor gas: required 31384 |
| 256 zero bytes | 31,384 | `floor_gas` | required 31384 |
| creation, 64 zero bytes | 28,096 | `floor_gas` | required 28096 |
| 256 bytes plus 1 access-list address | 32,664 | `floor_gas` | required 32664 |
| initcode 131,072 / 131,073 | — | `initcode_size` | create initcode size limit exceeded: limit 131072, got 131073 |
| floor 16,777,176 / 16,777,240 | — | `execution_gas_cap` | intrinsic gas exceeds cap: required 16777240, cap 16777216 |

Without an access list, the floor (64 per byte) always exceeds a creation's initcode intrinsic (at most 16
+ 2/32 per byte), so the initcode word cost binds only with an access list. The "one initcode word" case
covers it.

## 4. Completeness: every execution error that invalidates a P1 block

**Transaction errors** (evm2 `HandlerError`, raised as `BlockValidationError::InvalidTx` through
`map_transaction_error`, `src/block/ethereum/execution.rs:97-167`):

| evm2 error (where) | Excluded by |
|---|---|
| `UnsupportedTransactionType` | `tx_type`; also import's `check_profile1_tx_type` (`n42-consensus/src/adapter.rs:490-500`) |
| `InvalidChainId`, `MissingChainId` (`ethereum/mod.rs:367-382`; legacy `allow_missing = true`, `legacy.rs:40`) | `chain_id` (none refused too: stricter) |
| `PriorityFeeGreaterThanMaxFee` (`:294-305`) | `priority_fee_above_fee_cap` |
| `FeeCapLessThanBaseFee` (`:283-291`) | `fee_cap_below_base_fee` |
| `EmptyAuthorizationList` (`eip7702.rs:44-46`) | `empty_authorization_list` |
| `CreateInitCodeSizeLimit` (`:385-396`) | `initcode_size` |
| `NonceOverflow` (`:399-404`) | `nonce_max` |
| `IntrinsicGasTooLow` (`:407-418`; `initial_state_gas` is 0 under EIP-2780, `eip7702.rs:72-76`, `legacy.rs:49-51`) | `intrinsic_gas` |
| `GasLimitBelowFloor` (`:421-426`) | `floor_gas` |
| `IntrinsicGasGreaterThanCap` (`:347-364`) | `execution_gas_cap` |
| `TxGasLimitGreaterThanCap` (`:336-343`, 2^32 − 1) | `block_gas` (480M < 2^32 − 1) |
| `GasLimitMoreThanBlock` (`:317-332`) | `block_gas` |
| `RejectCallerWithCode` (`:441-445`) | `sender_code` (stricter: the designator too) |
| `InvalidNonce` (`:447-449`) | `nonce` + criterion (`sender_code`, `authority_is_sender`) |
| `InsufficientFunds` (`:450-455`; `max_gas_cost + value`, saturating) | `balance` + criterion |
| blob errors (`BlobFeeCapLessThanBlobBaseFee`, `EmptyBlobs`, `TooManyBlobs`, `BlobVersionNotSupported`) | `tx_type` (no type 3) |
| `Database`, `Fatal`, `WrongTransactionType`; `EVM{..}` with a database error (`execution.rs:160-163`) | not a verdict on the block (local) |
| N42 glue: payload decode / sender recovery (`n42-execution/src/evm_config.rs:431,470`) | `tx_decode`, `signature` |
| N42 glue: `restored_slots.rs:384-391,507-511` | builder-only (parallel batches / pre-executed transfer); not on import |
| N42 glue: `fast_transfer::transfer` (`fast_transfer.rs:191-283`) | its own `?`s are database reads; transaction rules come from the stock `prepare` |

**Block-level errors** (evm2 `src/block/error.rs:34-119`):

| Error | Argument |
|---|---|
| `TransactionGasLimitMoreThanAvailableBlockGas` (`block/ethereum/mod.rs:514-541`, EIP-8037 regular = min(gasLimit, 2^24), state = gasLimit) | each transaction consumes at most its gas limit in each dimension and at least its floor, which `floor_gas` keeps ≤ gasLimit; `block_gas` keeps Σ gasLimit ≤ header.gasLimit (draft section 8 item 4) |
| `BlockGasExceeded`, `IncrementBalanceFailed` | not raised in the vendored evm2; withdrawal increments saturate (`execution.rs:629`) |
| `TransactionBlobGasMoreThanAvailableBlockBlobGas` (`mod.rs:392-405`) | no blob transaction (`tx_type`); reth sets no per-block blob gas cap |
| `MissingParentBeaconBlockRoot`, `CancunGenesisParentBeaconBlockRootNotZero` (`execution.rs:275-286`) | header shape; the P1 gate requires it present |
| `BeaconRootContractCall`, `BlockHashContractCall` | a revert is tolerated (`execution.rs:487-488`); only a handler error fails |
| `WithdrawalRequestsContractCall`, `ConsolidationRequestsContractCall` (`execution.rs:423-505`) | P1 genesis predeploys; no user transaction can change their code; the dequeue does not revert (AM25). EIP-8282 calls are off on a native chain (`evm_config.rs:113-133`) |
| `DepositRequestDecode` (`execution.rs:338-356`) | **finding F2 for n42-26:** P1 admits no `depositContractAddress` genesis key (`n42-chainspec/src/profile1/config.rs:21-47`), so reth's `deposit_contract()` is `None` and evm2 falls back to the **mainnet** deposit address `0x00000000219ab540356cBB839Cbe05303d7705Fa` (`execution.rs:327`) and parses its logs every block. That address has no code on P1, and no transaction can put code there (CREATE/CREATE2 would need a preimage), so no block can make the decode fail. No id needed. |

**Header/body checks of the import that the vote must not outrun.** "Pre-vote" means the header gate
(`profile1_header.rs:299-454`, reached from `execution_bridge.rs:990`) or this check.

| Import check (file:line) | Before the vote? | Id / argument |
|---|---|---|
| transactions root vs body (`engine_validator.rs:318-337` hash binding; reth `validation.rs:172-180` through `adapter.rs:548-557`) | **now yes** | `tx_root` |
| withdrawals root vs body (`engine_validator.rs:326-337`; `adapter.rs:158-200` `normalize_gov5_rewards`) | **now yes** | `rewards_root` |
| withdrawals equal `devBlockReward` to coinbase and faucet | **not checked by import at all** (only a test, `profile1_header.rs:1612`) | `rewards_root` (pre-vote, stricter than import). **Finding:** import accepts a block whose leader paid itself other rewards; the vote rule now refuses it. Import should get the same check |
| RLP block size ≤ `maxBlockBytes` (`adapter.rs:519-532`; reth's 8 MiB never sees the transactions, `:533-547`) | **now yes** | `block_size` |
| P1 transaction types (`adapter.rs:490-500`) | yes | `tx_type` |
| blob gas used / excess blob gas (reth `validation.rs:246,422-450`) | yes: gate B9 `profile1_header.rs:362` (both 0) | header gate |
| requests hash (presence: reth Prague; value: carried, `qmdb_state_root.rs:2837`) | yes: gate B8 `:358`; value: carried-field check `el/deferred.rs` | AM19 carried fields |
| state root, receipts root, logs bloom, gas used (carried, `qmdb_state_root.rs:2803-2862`; `gas_used ≤ gas_limit` reth `validation.rs:22`) | yes: carried-field check; gate `:382` | AM19 carried fields |
| post-execution gas used / receipts / requests (`adapter.rs:372-373`) | n/a: tautologies under deferred execution | none |
| gas limit (reth ramp `validation.rs:375-412`) | yes: gate A23 `:376` (fixed) | header gate |
| base fee vs parent (`validation.rs:326`) | yes: gate B14 `:386-397` | header gate |
| extra data (`engine_validator.rs:85`, `adapter.rs:52-81`) | yes: gate B1 `:316`, seal `:446` | header gate |
| timestamp (`adapter.rs:640-652`) | yes: gate B4 `:354`, live bound `:947` | header gate |
| ommers / difficulty / nonce / mixHash (`engine_validator.rs:171-177,322-323`; reth `validation.rs:204`) | yes: gate B3 `:326-338` | header gate |
| coinbase, slot number (hash binding `engine_validator.rs:324`) | yes: gate `:344`, B10 `:369` | header gate |
| **parentBeaconBlockRoot value: committee-evidence link** (`adapter.rs:607` `pool.verify_parent_link`) | **no** | **open:** a block whose root is not the parent's evidence passes the gate and the check, then fails import. It needs an id (proposed `parent_beacon_root`) or a gate rule; until then `vote_gate_executed` (PR #99) is what covers it |
| **payload fields other than transactions and withdrawals vs the admitted header** (number, timestamp, gas limit, base fee, fee recipient, prevRandao, extra data, carried roots, blob fields, parent beacon root; import rebuilds the header from the payload and requires the voted hash, `engine_validator.rs:299,337`) | **no** (only the payload's claimed `block_hash` is compared, `execution_bridge.rs:1171`) | **open:** the check reads these fields from the admitted header, and import reads them from the payload; a leader that sends a payload inconsistent with its header gets the vote and fails import. Proposed id `payload_hash`: rebuild the header from the payload with import's own conversion (`N42EngineValidator::convert_payload_to_block`) and require the voted hash. Not done here: it needs gov5-shaped extra data in the test fixtures and doubles the conversion cost; PR #99's `vote_gate_executed` covers it meanwhile |

**Direct answer on the size cap.** n42-26's import enforces the Profile-1 form of EIP-7934 (AM2:
`hotstuff.maxBlockBytes` is the only bound, at every fork) at `crates/n42-consensus/src/adapter.rs:519-532`.
Before this branch, nothing enforced it before the vote: the header gate has no size, the deferred check had
none, and only the gov5 gossip topic's decoded-size cap bounded it on one path
(`n42-network/src/service.rs:2860`). The direct block channel allows up to 256 MiB (`block_direct.rs:17`).
It is now the `block_size` id, measured exactly as import measures it.

A related builder detail: the builder's estimate uses a 1,024-byte header allowance
(`native_payload.rs`). A P1 header carries up to 4,096 bytes of extra data (the QC), so a block within 3 KB
of the limit could be built over it. With realistic `maxBlockBytes` this cannot happen. If it ever matters,
the allowance should be the largest P1 header.

## 5. Text for the draft (n42-26 does not edit rs's file)

**Section 10, n42-26 column** (pin: this branch). Lines are
`crates/n42-consensus-service/src/deferred_check.rs` unless marked `deferred.rs`
(`crates/n42-node/src/el/deferred.rs`).

| Id | n42-26 P1 path |
|---|---|
| `vote_gate_executed` | not on this branch (PR #99, `fix/deferred-check-retry`: Round 1 needs the check's Checked and a Valid import) |
| `tx_decode` | `:613-619` (in order, with stage 0) |
| `tx_type` | `:505-510` |
| `chain_id` | `:511-524` (none: refused) |
| `signature` | `:525-532` |
| `priority_fee_above_fee_cap` | `:541-547` |
| `fee_cap_below_base_fee` | `:549-555` |
| `empty_authorization_list` | `:556-561` |
| `initcode_size` | `:562-567` |
| `nonce_max` | `:568-570` |
| `intrinsic_gas` | `:579-587` |
| `floor_gas` | `:588-596` |
| `execution_gas_cap` | `:597-603` |
| `block_gas` | `:626-633` (sum, after stage 1) |
| `authority_is_sender` | `:636-645` (either order, self-sponsored; recovery `:409-419`) |
| `sender_code` | `:709-718` (designator refused) |
| `nonce` | `:721-729` |
| `balance` | `:734-751` (parent only) |
| overflow refusals | no wrap: `intrinsic_gas` / `floor_gas` / `balance` |
| binding (n42-26, proposed) | `tx_root`, `rewards_root`, `block_size`: `deferred.rs:381-445`, before stage 0 |

Vectors: 74 of 74 by outcome and id, through the crate's check and through the node's `DeferredChecker`.

**Section 9.3 rows (n42-26)**:

> n42-26 executes with evm2 `66687c18` through `N42EvmConfig`. N42's factory takes evm2's stock version
> and registry; the fast-transfer path (off unless `N42_FAST_TRANSFER=1`) runs the stock `prepare`. So
> section 9.1's transaction table applies unchanged. n42-26's own glue adds no block-content error: payload
> decode and sender recovery (`n42-execution/src/evm_config.rs:431,470`) are `tx_decode` / `signature`;
> `restored_slots.rs` errors are builder-only.
>
> Block level, n42-26 adds these import checks:
> - the P1 type list (`adapter.rs:490-500`, = `tx_type`);
> - the RLP size cap (`adapter.rs:519-532`, = `block_size`, new id);
> - the header/body binding (`engine_validator.rs:299-337`, = `tx_root` and `rewards_root`, new ids;
>   the remaining payload fields are open, proposed `payload_hash`);
> - the committee-evidence link of `parentBeaconBlockRoot` (`adapter.rs:607`, open, proposed
>   `parent_beacon_root`).
>
> F2 for n42-26: with no `depositContractAddress` in a P1 genesis, evm2 parses logs of the mainnet deposit
> address, which has no code on P1; no block can trigger `DepositRequestDecode`.
>
> n42-26 import does not compare the withdrawals with `devBlockReward`; the pre-vote `rewards_root` does.

## 6. gov5's five shapes and the controls

`profile1_includability_final.rs`, through the real `DeferredChecker`, with the stock import on the same
block:

| Shape | Import | Check |
|---|---|---|
| 1 credit to a fresh account at 21,000 / 100,000 gas; cascade | fails | `balance` |
| 2 credit from an underfunded type-4 payer (existing and fresh authority) | fails | `balance` |
| 3 payee delegated in the block to reverting code (payee nonce 0 and 1) | fails | `authority_is_sender` |
| 4 authority then sender | fails | `authority_is_sender` |
| 4 sender then authority (nonce n and n+1), authority then sender at nonce 1 | imports | `authority_is_sender` (the rule refuses both orders) |
| 4 self-sponsored (with a later transaction / alone) | fails / imports | `authority_is_sender` |
| 5 gas between intrinsic and floor; floor over 2^24 at gas 40M / at 2^24 | fails | `floor_gas`; `execution_gas_cap` / `floor_gas` |
| sender delegated at the parent | imports | `sender_code` |

Controls, each Checked by the check and accepted by the import:
- the spender funded at the parent;
- a payment to a fresh account alone;
- a type-4 payer with enough gas;
- a delegation plus a payment without the payee spending;
- a relayed authorization;
- generous calldata gas.

**Arrival order.** `verdict_does_not_depend_on_arrival_order` covers three 170M transfers (`block_gas`)
and "sender then authority" (`authority_is_sender`). Both blocks import successfully. Each is checked
before and after its own result is filed, with the same Refused verdict and id.

**Builder.** `builder_blocks_pass_the_check` runs the real `default_n42_payload` on shapes 1, 4, 4
(self-sponsored), 5, the delegated sender, and the controls. Each built block is Checked and imports. The
builder leaves out exactly what the rule refuses; in shape 4 (equal tips) exactly one of the two is
included.

## 7. Tests updated

- `deferred_check.rs` unit tests rewritten for the new API. The credit test became `no_in_block_credit` (a
  sender paid earlier in the block is refused as `balance`). The builder test checks ids, the authority
  rule both ways, and builder = check.
- `crates/n42-node/tests/deferred_check_speed.rs`: its proposal commits to the transactions root and the
  rewards (V2 payload with withdrawals). The decode case now expects `signature` at tx 1 ahead of a decode
  failure at tx 20 (stage 0 runs by index, draft 3.3).
- `includability_property.rs` (PR #98, `test/p1-eip8037-boundary`) is not on main; it is not touched here.

## 8. Mutations

Each mutation was applied to the committed tree, run, and reverted with `git checkout -- <file>`. Every
one fails at least one test:

| Mutation | Failing tests |
|---|---|
| drop `authority_is_sender` (stage 3) | `every_vector_by_outcome_and_check_id`; `gov5_shape3_credit_to_payee_delegated_in_block`, `gov5_shape4_authority_is_sender` |
| drop `floor_gas` | vectors; `gas_boundaries_floor` |
| drop `execution_gas_cap` | vectors; `gas_boundaries_caps` |
| drop `sender_code` | vectors |
| weaken `balance` (1 ETH of slack) | vectors; `gov5_shape1_credit_to_fresh_account` |
| restore the "already executed" shortcut | `verdict_does_not_depend_on_arrival_order` |
| drop `tx_root` | `binding_tx_root_and_rewards_root` |
| drop `rewards_root` | `binding_tx_root_and_rewards_root` |
| builder: drop its authority rule | `builder_blocks_pass_the_check` |

## 9. Status and next

Done:
- the rule in the check and the builder;
- ids;
- the binding stage;
- the shortcut removal;
- the vectors (74/74, twice);
- the shapes;
- the gas boundaries;
- builder = check;
- completeness tables;
- the draft text.

Clippy `-D warnings` is clean on `n42-consensus-service`, `n42-node` and `n42-node-bin` (all targets).
Tests pass:
- `n42-consensus-service` (all);
- `n42-node` lib;
- `profile1_includability_final`, `deferred_check_speed`, `profile1_deferred`, `profile1_vectors`,
  `profile1_import`, `profile1_status0`, `build_on_output`.

Open:
- `payload_hash` and `parent_beacon_root` (section 4), and whether they become draft ids;
- the y-parity id (section 2);
- import should check rewards against `devBlockReward`;
- the binding cost (one transactions trie per check) is not yet measured at 163k transactions;
- merge order with PR #99, which makes `Retry` hold Round 1.

## 10. Follow-ups: binding ids, body shape, 0x50, and draft r3.1

### Commits

| Commit | Content |
|---|---|
| 122f06c | port of PR #98's tests (property test, deploy size, state dim, Σ gasLimit) |
| 35d31b7 | y-parity outside 0/1: either `tx_decode` or `signature` |
| b4298da | `payload_header` (import's `convert_payload_to_block`) and `committee_evidence` (import's `verify_parent_link`) checked before the vote |
| aaa3144 | builder size estimate reserves the largest Profile-1 header (4,827 bytes with a 4,096-byte extra) |
| fc49579 | ruled body shape, checked where the wire body is decoded: `body_verifiers` (verifier list not exactly empty) and `body_zkproof` (any fifth element, empty included) |
| 3d41386 | 0x50 AltSig transaction: `tx_type` in the check, and the builder does not admit it |
| (this commit) | every stage-H id, plus the r3.1 vector file |

### Draft r3.1 (n42-rs main `b24284521`)

The vector file has 169 vectors, schema `-3`, sha256 `d2e54aa6…7eac`. It replaces r2 and r3, which were never committed on their own: r2 was used only during development, and r3 ran 163/163 in the crate and 160/163 on the node path, with the same three mismatches. Under r3 the outcome binds, and `check` is the set of violated ids. A refusal agrees when its id is in that set.

Each stage-H id maps to the function import runs:
- `header_form` and `header_link` come from `validate_profile1_header`, now split into three functions:
  - `check_profile1_header_form`: B1 layout, B3 constants, B8 presence, B9, B10, A23;
  - `check_profile1_header_link`: parent hash and number, B4 import half, B14;
  - `check_profile1_gas_used`: B13.

  `validate_profile1_header` still runs all three with the same checks; only the order inside it changed. The pre-vote gate (`execution_bridge`) calls it as before. `Profile1HeaderInvalid::check_id` maps each error to its id. The seal, proposer, QC, view and clock map to no id, because they sit outside the rule.
- `deferred_fields`: the DeferredChecker's carried-field compare and B13.
- `rewards_root` / `rewards_body`: `check_rewards` checks the header root against the paid list, then the body list against it. The paid list is `profile1_block_rewards`, i.e. `[(coinbase, R), (devFaucetAddress, R)]` with a flat keccak root (`gov5_native_rewards_root`). The node takes it from `Gov5WithdrawalSource::from_genesis`, as its builder does. The function from `fix/p1-import-rewards` (7e3bcb7) was not on main, so this branch implements the same derivation itself. Unify the two after #100 lands.
- `block_size`: measured on the wire block (`profile1_block_wire_length`), which is at least import's measure. The builder counts transactions as RLP strings and rewards in wei, as the wire carries them.
- `tx_decode` at the wire: `Gov5BlockError::TransactionDecode`. Every wire error now has a `check_id`.

The tests expand the 22,858-transaction template: RFC 6979 signatures, checked against `first` / `last`. The header's transaction root and the voted hash bind the expansion.

Results:
- **This crate's check** (stage H in the draft's order, then `check_block`): 169/169.
- **The node vote path** (wire decode → proposal hash → header gate form/link → `build_gov5_gossip_execution_data` → `DeferredChecker`, with overrides for the synthetic committee link and the per-vector `maxBlockBytes`): 166/169. The three are asserted exactly: `refuse_rewards_body_{amount,dropped,added}`. The wire decode compares the body's rewards root with the header's before the check runs. It refuses the block, but without the paid list it calls the error `rewards_root`. rs's import has the same limitation.

### Mutations (stage H, run against r2 during development; the r3.1 runners check the same paths)

| Mutation | Failing tests |
|---|---|
| drop `rewards_body` in `check_rewards` | crate vector runner. The node keeps a second guard: payload withdrawals must equal the paid list. |
| drop B9 (`header_form`) | crate vector runner and node vote-path runner |
| drop B14 (`header_link`) | crate vector runner and node vote-path runner |

### Next

- Name the side in the wire decode: give it the paid list, or let it defer the rewards compare to the check on P1.
- Reuse #100's reward derivation once it is merged.

## 11. Import vs gov5 on r3.1, block_size wire measure, intake evidence

**Design decisions**
- Coordinator ruling: B15 `block_size` is measured on the canonical gov5 wire encoding of the whole block, for both vote and import. There is now one function, `n42_consensus::profile1_wire` (`profile1_block_wire_length`, `profile1_sealed_block_wire_length`).
  - It measures: the native header bytes, each transaction as an RLP string of its 2718 envelope (legacy included), the empty verifier list, and rewards as `[address, wei]`.
  - It is used at import (adapter.rs, replacing reth `Block::rlp_length`), by the DeferredChecker, and by the builder. `n42_network` re-exports it. `block_rlp_length` is removed.
- Vote-only rules stay vote-only: chain_id for legacy, declared block gas, authority_is_sender, sender_code, balance. No import path enforces them.

**Implementation**
- `crates/n42-node/tests/profile1_import_vectors.rs` runs each r3.1 vector in its own process, because the registries are process-wide. The steps are the gov5 wire decode, then the hash binding (`votedBlockHash`), the real `Profile1ImportGate` (all but the zero seal), the emulated committee link, `build_gov5_gossip_execution_data`, and reth `validate_block_with_state`.
- Always-run tests:
  - `block_size_at_import_is_the_wire_length`;
  - `header_vectors_through_the_import_gate`;
  - with `P1_IMPORT_ALL`, `committee_evidence_with_the_node_pool`, which uses the pool from `CommitteePoolConfig::from_genesis`. That pool refuses every vector, because the vector links are labels.

**Results** (per-vector JSON in `crates/n42-consensus-service/testdata/p1_includability/`)

| Build | Differences from gov5 import |
|---|---|
| pin 1e35881 | 9: block_size_one_over, rewards_root ×3, body_verifiers ×2, body_zkproof ×2, balance_value_overflow |
| this branch (main + #100 + #101 + final rule) | 1: `refuse_balance_value_overflow` |
| branch + `fix/upfront-cost-overflow` 0950478 (local merge) | 0 |

- Mutation: restoring `block.rlp_length()` in adapter.rs fails `block_size_at_import_is_the_wire_length`.

**Problems found:** three intake paths never run `validate_profile1_header`:
- authenticated Engine API newPayload + FCU, which is bound only to the 24-element hash;
- reth devp2p backfill;
- CLI `import` / `import-era` / `stage`, built with EthBeaconConsensus.

They are reported to the coordinator and are not changed here.

**Next:** merge fix/upfront-cost-overflow; decide whether to close or gate the three paths above.
