# devlog-254: Profile-1 precompile conformance and the full hardfork set (test only)

Date: 2026-12-06. Branch `test/p1-precompile-suites-forkset`. No production code changes.
Report: `/data/n42-build/audit-notes/devnet/precompile-suites-p1-n42-26.md`.

## 1. Design decisions

- **Through this node's own executor, not library unit tests.** Every vector runs on `N42EvmConfig` built from a
  Profile-1 chain spec (`profile1_chain_spec`; evm2 AMSTERDAM via `amsterdamTime`, AM1). Each vector is checked three
  ways, the same three the other Profile-1 clients use:
  - (a) a direct call on the block's EVM with exactly G (and G-1 must fail), through evm2's system-call entry: no
    envelope, no intrinsic, no cap;
  - (b) the address is in that EVM's precompile registry;
  - (c) signed type-2 transactions in a Profile-1 block (pre-execution system calls, the transactions, `finish()`).
    One goes to the precompile; its receipt gas must be max(intrinsic + G, floor), using the environment's own
    validation gas rules. Two go to a proxy that STATICCALLs with exactly G and G-1. The proxy pins G even where the
    calldata floor sets the receipt gas.
- **Transactions that cannot exist on P1 are classed, not skipped.** Where max(intrinsic, floor) > 2^24 (EIP-7825), the
  executor must refuse the tx and the vector is checked by (a)/(b) only. This applies to g1msm-2048, g1msm-4877 and
  g2msm-1024, the same three gov5 names. Where intrinsic + G > cap, the tx must fail; no vector falls there.
- **Sources.**
  - Primary: the 60 files every P1 client runs: go-ethereum 91bc0a94 `core/vm/testdata/precompiles` (29 files) and
    EEST 10eaa63d vector files (31 files), 2843 vectors. All 60 sha256 match gov5's README.
  - Considered and not used: EEST fixtures (state tests). Their post-state roots assume Ethereum's MPT and fork rules,
    not P1 (QMDB root, Amsterdam execution), so only the raw vector files are comparable.
  - The upstream files are not committed (go-ethereum LGPL-3.0, multi-MB MSM files). They are env-gated
    (`N42_PRECOMPILE_VECTORS`, `N42_PRECOMPILE_VECTORS_EXTRA`). Each run directory has a MANIFEST.tsv with url + sha256,
    and the committed README lists every revision and digest.
  - The partner clients' shared vectors are committed under `crates/n42-node/testdata/profile1/shared-vectors` and run
    in CI: gov5 P256 length v2, gov5 derived v1, and n42-rs p1-7702-oog-v2.
- **MODEXP gas oracle.** The test prices every MODEXP input itself (EIP-7883 with EIP-7823 bounds). The oracle must
  reproduce the Osaka gas of `modexp_eip7883.json` and EEST `eip7883/vectors.json` (91 values). `modexp.json`,
  `modexp_eip2565.json` and `eip7883/legacy.json` then take the oracle price.
- **0x0302 is not asserted here.** The active-set test requires the Osaka 18 to be active, checks that the registry
  matches the EVM factory, and only reports addresses beyond the Osaka set. Whether 0x0302 is active on P1 is owned by
  `fix/p1-no-randomness-precompile` (#141). This test passes whether #141 merges before or after.

## 2. Implementation

- `crates/n42-node/tests/profile1_precompile_suites.rs`:
  - `P1` holds the chain spec, the genesis state plus a funded key and the proxy, the header, the validation gas rules
    and the registry;
  - `P1::run` runs a block of calls; `P1::direct` makes the system-call calls; `check` runs the three ways and the
    classes;
  - tests: the active-set/spec test, 34 committed edge cases, the shared P256 length v2 and derived v1 vectors, the
    60-file primary run and the appendix (EIPs assets + c-kzg-4844).
- `crates/n42-node/tests/profile1_7702_oog.rs`: n42-rs's 7702 runtime-OOG vector on genesis_8s with chainId 94, with
  every post-state field compared. It also checks that the 22,815 tx makes a block import invalid: pre-execution
  consensus accepts the block (its withdrawals are the B6 rewards), and the import `BasicBlockExecutor` refuses it.
- `crates/n42-chainspec/tests/profile1_vectors.rs`:
  - `profile1_chain_spec_has_exactly_the_profile1_forks`: reth's fork list is exactly Frontier..London Block(0),
    Paris TTD 0, Shanghai..Osaka Timestamp(0). Every other variant is inactive; Bpo1-5, Bogota and Amsterdam are
    Never; blob params are Osaka's at every time.
  - `a_profile1_genesis_naming_a_later_fork_is_refused`: covers BPO / Bogota / unknown fork keys and the
    blobSchedule entries.

## 3. Problems and findings

- The EIP-7951 assets file still carries Gas 3450 (the RIP-7212 price) on all 781 vectors. The appendix checks them
  against 6900.
- `config.blobSchedule.{bpo1, amsterdam, bogota, ...}` is accepted by `profile1_chain_spec` when extraData is empty (the
  pre-AM39 replay path). It is refused at init / node start and at parse once extraData is written (AM39 configDigest).
  An entry names no activation, so nothing becomes active. The test asserts the current behaviour; no fix in this PR.
- P256VERIFY input length: n42-26 follows EIP-7951 (any length other than 160 returns empty at 6900). gov5 had a
  zero-pad / truncate split there.
- Clippy (edition 2024): nested `if let` replaced with let-chains.

## 4. Status

- [x] Primary 60 files: 2843/2843 (on the mx7702 genesis, chain 4350).
- [x] gov5 derived v1: 39/39. P256 length v2: 11/11. Edge cases: 34/34. Appendix: 1376/1376.
- [x] p1-7702-oog-v2: all fields (including the block receiptsRoot and gasUsed); the 22,815 block is refused by import.
- [x] Hardfork set and refusal tests.
- [x] clippy -D warnings on n42-chainspec and n42-node; per-target tests pass with the env vars unset.

## 5. Next

- Once `fix/p1-no-randomness-precompile` merges, the active set is the Osaka 18 (the test already allows that).
- Further shared vectors (gov5 fused-ops-v1, EVM opcodes 0x0c-0x0f) can join `shared-vectors/` the same way.

## 6. EEST state and transaction tests on Profile 1 (2027-01-01, test only)

- **Design.** Section 1 left the state tests out because of their Merkle roots. The v21.0.3 files hold the whole
  post-state and the receipt, so status, gas, logs and every account are compared with the file, and the QMDB root with
  the other clients. `profile1_state_tests` stands in `crates/n42-node/tests/eest_fixtures.rs`, whose executor and
  comparison it uses, not in `profile1_precompile_suites.rs`: less code.
- **Road.** `N42EvmConfig` of a Profile-1 chain with id 1, `amsterdamTime` 0 or never; `gov5_qmdb_genesis_tree` for the
  pre-state and `gov5_block_operations` for the transaction's changes. PREVRANDAO 0, slot = number, no blob gas.
- **Result.** 30,027 cases (Osaka and Amsterdam without type 3): every answer is the fixture's but for 49 that Profile 1
  decides otherwise, 13 by the slot and 36 by PREVRANDAO. Each of the 49 agrees when it is run again with the fixture's
  own value, and the two counts are asserted. The file of lines is the one of the other clients byte for byte (sha256
  3443d328f9a7576e9c75ec49fe22ff97f5c4a461ec713ec5bd5ed96dfc27849c), also with `N42_FAST_TRANSFER=1`.
- **Transaction tests.** The Osaka and Amsterdam results through the Profile-1 pool rules: no difference.
- **Not covered.** One transaction a block: block gas, requests and the history contract are not touched. The rules that
  refuse a whole block for its sender or its authorizations stand before the executor and don't run here.
- **To run.** `N42_EEST_FIXTURES=<release>/fixtures N42_EEST_FILTER=state_tests/for_ N42_P1_EEST_LINES=<file>
  cargo test --release -p n42-node --test eest_fixtures profile1_state` (about 5 s on 4 CPUs). Without
  `N42_P1_EEST_LINES` the test is passed over.

## 7. EEST block tests on Profile 1 (2027-01-01, test only)

- **Design.** The cases of Osaka and Amsterdam with several transactions in a block and without a refused block, a type 3
  or a withdrawal: 1,364 cases, 1,783 blocks. `profile1_block_tests` runs each block with the block executor (calls at
  the start, transactions, requests and end) and with `parallel_build::import_block`, and compares result and QMDB
  changes of the two. BLOCKHASH and the history contract answer the fixture's hashes.
- **Result.** Every block runs; status and gas of each receipt are the fixture's where it has receipts; the two roads
  agree wherever the second takes the block. The sum of the lines is pinned (sha256
  3da321bbcde872030e87bccaa277d7055edeba74a6b15eca66f7e03987ecc56b), also with `N42_FAST_TRANSFER=1`.
- **How much of the fast road this shows.** Little: it took 10 of the 1,783 blocks. 998 don't begin with a plain
  transfer, 774 are Amsterdam blocks, whose gas rules the batches don't reproduce, and one was declined at the merge.
  Self-destruct, cleared storage and 7702 run on the serial road here.
- **Not covered.** The engine's own prefetch and the payload cache, and the rules that refuse a block before it runs.
- **To run.** As in section 6 with `N42_EEST_FILTER=blockchain_tests/for_ N42_P1_EEST_BLOCK_LINES=<file>` and
  `profile1_block` (about 8 s on 4 CPUs).
