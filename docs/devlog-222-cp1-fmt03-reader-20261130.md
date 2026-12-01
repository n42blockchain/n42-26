# Devlog 222 — CP1: streaming FMT_03_TOMBSTONE reader into the split QMDB tree

Date: 2026-11-30. Branch `feat/cp1-fmt03` from main fdf5d6f.
Spec: n42-rs `docs/CP1_CHECKPOINT_START.md` at 2b10bfa45 (n42-26's review applied), section 5. Vectors: rs 76518b080 (manifest as of 759df0511), `crates/n42/twig-core/testdata/cp1/`.

## Why

CP1 lets a Profile-1 member start at a committed height H from files, with no trust switch. The state's QMDB root must be recomputed from an exported tree, and the coordinator ruled that FMT_03_TOMBSTONE (`N42QMDB\x03`) is the only accepted form. n42-26 read only FMT_01 (`\x01`) and gov5's leaf-form FMT_02 (`\x02`). This is the first CP1 item and the one that lets n42-26 join the replay-data round (chain at ~14.57M blocks, ~140M slots).

## Design

- The reader streams straight into `QmdbLeafTree`, the split tree the node already runs on. A sealed twig is kept as its frozen leaf root plus 256 bytes of bits, the open twig as a heap, and live entries in the key index. At no point is the full slot log (`QmdbCompatTree`, ~4 GB of heaps at 63M slots) materialised.
- Records are collected per twig. Live and dead-with-payload slots are hashed with `hash_leaf`, and a tombstone contributes its leaf hash. Batches of 256 twigs are folded to their leaf roots on all cores, then pushed with their live entries. A kind-3 record is pushed as a sealed twig on its leaf root with zero bits.
- Nothing is trusted except the dead leaf hashes and dead-twig leaf roots, which the recomputed root commits to. The result must equal the header's root. Binding that root to `header(H+1).stateRoot` under a verified Commit QC is the caller's job (next CP1 item).
- Refusals:
  - a magic other than `\x03`, so FMT_01 and FMT_02 are refused;
  - entry count ≠ next slot;
  - a non-contiguous slot;
  - an unknown kind;
  - a value over 16 MiB;
  - a kind-3 record that is not one whole twig inside the log (off a twig start, count ≠ 2048, or past the end);
  - more or fewer tombstone records than the header says (kind 3 counts once);
  - a Blake3 trailer mismatch;
  - trailing bytes;
  - a duplicate live key;
  - a root mismatch.
- `LeafTreeBuilder` gained `push_live_in_pushed_twig`, so a stream can interleave twigs and their live entries. `push_live` keeps its "all twigs first" check for the leaf-form path. The builder no longer reserves the header's twig count unbounded, but at most 2^20 entries, so a lying header fails on its records and not on an allocation.
- Naming: n42-26's `PORTABLE_SNAPSHOT_MAGIC_V2` constants were the leaf-form magic `\x02`. They are renamed `PORTABLE_SNAPSHOT_MAGIC_LEAF_FORM`, so they cannot be confused with the draft's former "v2" (`\x03`). The new constant is `FMT03_MAGIC`.

## Tests (`crates/n42-twig-core/src/qmdb_leaf_tree/fmt03/tests.rs`)

- **All four rs vectors match byte for byte:** sha256, size, root, chain id, genesis, block number and hash, next slot, the live count, and the record counts by kind. The four cases are:
  - a hollow kind-3 twig;
  - tombstones across a twig boundary;
  - an open partial twig;
  - an open twig with no live slot (tombstones, never kind 3).
  The imported tree's leaf form reads back to the same root, and a write moves the root.
- **Refusals of altered streams:**
  - a flipped byte (digest);
  - a resealed wrong tombstone hash, live value, or dead-twig root (root);
  - a live slot relabelled kind 0 (root);
  - kind 4;
  - a slot out of order;
  - the header tombstone count ±1;
  - a trailing byte;
  - truncation;
  - magics `\x01` and `\x02`;
  - a kind-3 count of 2047;
  - a kind-3 record running past the log.
- A synthetic lazily generated stream round-trips (root computed, written, re-read and checked; a wrong root is refused).

## Scale (ignored test `fmt03_import_scale`, release, CPUs 128-191)

The stream is synthetic with the replay chain's ratio: 1/16 of slots live, 1/8 of full twigs dead.

| slots | live | twigs | time | RSS growth |
| --- | --- | --- | --- | --- |
| 20M | 1.09M | 9,766 | 6.0 s | +173 MiB |
| 140M | 7.66M | 68,360 | 42.2 s | +1,297 MiB |

The time includes generating the stream. A real 4-5 GB file read from disk adds I/O. So the ~140M-slot import is about a minute and ~1.3 GiB, against hours for range catch-up.

## Status and next

- [x] FMT_03 streaming reader + rs vectors + refusals + scale measurement.
- [ ] Anchor and bundle checks (`n42-cp1-bundle/1`): Commit QC for H+1 under the genesis set, the header chain, root equals `header(H+1).stateRoot`, the chain id and genesis, a non-empty datadir refused.
- [ ] Wire it into `n42-init-snapshot`, without `N42_GOV5_*` on P1, plus the state dump checked row by row against the tree.
- [ ] Floor ≥ q+2 from the highest verified QC/TC view in the bundle, plus the start log.
- [ ] Section 7: `n42_lowestAvailableBlock`, error -32010, and no dummy headers served.

## Part 2: bundle verification and `n42-init-snapshot --bundle` (CP1 sections 2-5, 7)

### Design decisions

- **Verify everything, then write.** `cp1::verify_bundle` (`bin/n42-node/src/cp1.rs`) only reads. It runs the manifest check, the anchor check, the FMT_03 import and the full dump check before the datadir is opened. A refused bundle leaves no datadir behind (tested). The dump is read a second time while it is written, and every row is checked against the tree again.
- **The genesis file is the only trust root.** The chain id and genesis hash come from the Profile-1 genesis header computed from the file, never from the bundle. AM39 (`check_profile1_start_genesis`) and Profile 1 itself are required. A genesis without `n42Profile` is refused for CP1, and a P1 genesis is refused for the old gov5 head mode.
- **Reuse, with a CP1 bound.** The payload goes through `CommitQcPayload::decode_bounded` and `check_commit_qc_reply_bounded`, both new in `n42-network` with the network limit unchanged at 256. The anchor QC goes through `verify_h2_v4_sync_anchor`: commit domain, zero changes hash, quorum of the genesis set. Headers above P go through `validate_profile1_header`, the import gate's rules. Dump rows are checked with `encode_gov5_account_value`, `gov5_account_key` and `gov5_storage_key`. CP1's bound is `CP1_MAX_COMMIT_QC_HEADERS = 512`: the QC's block at most 256 above P, down to max(P-255, 1).
- **Where the node starts from.** A Profile-1 node always took block zero as its QMDB execution base. That is the one node change: `load_profile1_execution_base` now looks for `cp1-anchor.json` in `N42_DATA_DIR`. If it is there, the base is the leaf-form file `gov5_qmdb_branches.bin.base.qmdb` written by init (`cp1_anchor::open_cp1_qmdb_store`). Its label (chain, genesis, P, hash P, root) must equal the record. P's executed fields must be in `executed_fields.log`, or the start is refused. The second part of the change: the start refusal "reth block N without a valid consensus snapshot" is lifted only when the reth head is exactly the recorded pivot (hash included). The engine then starts fresh, and AM43's abstain path governs its votes. Both changes are file-driven and P1-legal: no `N42_*` switch.

### Implementation

| What | Where |
| --- | --- |
| Manifest: format exactly `n42-cp1-bundle/1`, chain/genesis equal to the genesis file, depth 1, five data files listed, names without `/`, `\`, `..` or empty, every sha256 (streamed) | `cp1.rs` `check_manifest` |
| Anchor: headers P and P+1 decoded as canonical Profile-1 encodings, P+1 is P's child; payload bounded and linked from the QC's block down to exactly max(P-255,1), block 1 extends G; QC names a block in P+1..=P+256 (a QC on P refused); QC verified; payload holds P and P+1 byte-identical to the two files; `validate_profile1_header` on every header above P (B1-B4, B8-B14, seal, embedded QC naming a carried ancestor); manifest anchor fields equal what was found | `cp1.rs` `check_anchor` |
| q = max(anchor QC view, every embedded QC in the carried headers that verifies) | `cp1.rs` `check_anchor` |
| State root: magic `\x01`/`\x02` named and refused, `read_fmt03`, label chain/genesis/P/hash(P), root = header(P+1).stateRoot | `cp1.rs` `check_qmdb` |
| Dump: root line, ascending addresses, account leaf = gov5 encoding with keccak(code), non-zero slot = leaf, zero slot absent, coverage except retained `[0]` leaves | `cp1.rs` `DumpCheck`, `read_dump` |
| AM10 in the init binary | `cp1.rs` `refuse_forbidden_env` (process env passed in by `main`) |
| Empty target: node dir without consensus/QMDB files, reth datadir without blocks | `init_snapshot_main.rs` `refuse_used_node_dir`, `cp1_init` |
| Execution layer: dummy headers below max(P-255,1), real headers with hashes and `HeaderNumbers` up to P-1, block P sealed with its Profile-1 hash, empty changesets to P, stage checkpoints, state tables | `init_snapshot_main.rs` `cp1_init`, `import_state` |
| Node directory: QMDB base (leaf form v2, tmp+fsync+rename), P's executed fields = `ExecutedFields::carried_by(header P+1)`, native headers max(P-255,1)..=P, then `cp1-anchor.json` (pivot, hash, root, anchor block, QC view, q) last, read back | `init_snapshot_main.rs`, `cp1_anchor.rs` |
| Node start from it | `main.rs` `load_profile1_cp1_base`, `cp1_start` / `cp1_fresh_start` |

The init binary now parses `--chain` with the node's parser (`chainspec_parser.rs`), so a Profile-1 file gets its Profile-1 genesis hash. Other files go to reth's Ethereum parser as before. The gov5 head mode keeps its arguments and behaviour, and shares the state writer.

### Problems

- The CP1 payload exceeds the network's 256-header limit at P ≥ 256 (257 headers when the QC names P+1). It is decoded with a CP1 bound and the network limit is untouched (test `a_pivot_above_255_carries_exactly_255_ancestors`).
- The bin's dead-code lint: `Cp1Anchor::write` and `open_cp1_qmdb_store` are shared between the two binaries through `mod cp1_anchor`. Init reads the record back after writing it.

### Tests (`cargo test -p n42-node-bin --bin n42-init-snapshot`: 27 pass, 18 of them CP1)

The fixture (`cp1/fixture.rs`) is the AM39 test genesis with five deterministic BLS keys and the digest recomputed. Headers 1..P+k are sealed by their leaders, each embedding its parent's Commit QC. The state has live slots, tombstones (a changed balance, a cleared slot) and a retained empty account, and is written as FMT_03. The dump and manifest match it.

- **Accept:** P=3/k=1 gives q=4. P=3/k=3 gives a QC on block 6 with q=6. P=260 has 255 ancestors and a 257-header payload.
- **Negatives:**
  - a flipped byte in each of the five files (sha256);
  - the old format name, chain id, genesis hash, depth, a missing listed file, bad file names, and manifest anchor/root/pivot mismatches;
  - another genesis;
  - a QC signed for another genesis, a vote-domain QC, a QC with two of five signers;
  - a QC naming only P;
  - a chain that stops above max(P-255,1), a wrong next header, a wrong header P, a non-canonical header encoding;
  - a header above P sealed by the wrong key;
  - FMT_01 and FMT_02 magic;
  - a snapshot with another root, another chain label, another block;
  - a damaged stream;
  - a dump with one extra row, one missing row, a missing slot, a cleared slot written back, changed code, rows out of order, a wrong root line. A zero slot and the retained empty account written as rows are accepted;
  - forbidden variables;
  - a genesis without `n42Profile`.
- **End to end:** init writes a datadir. Reth's head is block 3 with the Profile-1 hashes of 0..3, header 3 as stored, ancestors indexed by hash, and the dump's accounts in `HashedAccounts`. The QMDB store opens on the base, while a record with another root or chain is refused. The executed fields of P equal header P+1's carried fields, and the native headers 1..3 are stored. A second init is refused ("already holds"), and so is a fresh node dir over a used reth datadir ("at block 3"). A forbidden variable or a bad bundle is refused before any datadir exists. A P1 genesis has no gov5 mode.
- `cargo test -p n42-network` passes (285 unit + integration). `cargo clippy -p n42-node-bin -p n42-network --all-targets -- -D warnings` is clean.

### Ambiguities resolved toward refusal

- The headers below P must reach **exactly** max(P-255, 1). n42-rs only checks the links.
- The QC may name at most P+256.
- Header files must be raw RLP in the canonical Profile-1 encoding. Hex is not accepted.
- An empty account row (`[0]`) is accepted only where QMDB holds that leaf. A zero-balance row that QMDB has no leaf for is refused, as in n42-rs.
- Headers below P are bound by hash links only, as in n42-rs. Their embedded QCs count toward q only when they verify.
- The record and the QMDB files go to the node's data directory (`--n42-data-dir`, default the reth datadir).

### Status and next

- [x] Anchor and bundle checks (`n42-cp1-bundle/1`).
- [x] `n42-init-snapshot --bundle` on Profile 1, without `N42_GOV5_*`, with the dump checked row by row.
- [x] q computed and recorded in `cp1-anchor.json`. The node takes its QMDB base from it.
- [ ] Not run yet: a live start of a node from a CP1 datadir with range catch-up from P+1, in a devnet round with gov5/n42-rs (spec section 9.1). The P1 header gate seeds the head only when its registry root is zero, as today.
- [ ] Floor ≥ q+2 from `cp1-anchor.json`, plus the start log (section 6).
- [ ] Section 7: `n42_lowestAvailableBlock`, error -32010, no dummy header served.

## CP1 floor bound q + 2 (ruling 3)

`persistence::check_cp1_vote_floor`: when `cp1-anchor.json` is present on a Profile-1 node and the journal is missing, a floor plan below `q + 2` refuses the start. q is the highest verified certificate view in the bundle, recorded by init. Abstaining stays allowed (no floor source), and an existing journal keeps its own floor. The start log line "AM43: effective vote floor" now carries `cp1_q`. The fleet-view read from 2f+1 RPCs (the v1.3 transitional rule) is a runbook step and is not in the node, per the CP1 ruling. With V14-1 the floor will come from view reports and is bounded by the same check. Unit test: `a_cp1_start_refuses_a_floor_below_q_plus_2`.

## Constructor-stored slots are in the QMDB write set

Context: gov5 found a replay-v2 bug in which the slots a constructor stores during a creation transaction were dropped from the QMDB write set. n42-58 asked each client to prove its own path is correct.

Test: `crates/n42-node/tests/constructor_slots_write_set.rs`.
- It builds one Profile-1 block (gov5's chain-94 config and environment from sample R1). The block contains:
  - a creation transaction whose constructor stores slots 0 and 1;
  - later calls in the same block that rewrite slot 0 and add slot 2;
  - a factory that deploys a child with the `CREATE` opcode, whose constructor slots are rewritten in the same block;
  - one constructor slot that is cleared again in the same block.
- The block is executed by `N42EvmConfig` (TrackingExecutor → reth → evm2), the same engine the node uses.
- `gov5_block_operations` turns the result into QMDB operations, and the test applies them to `QmdbLeafTree`.

Results:
- Every constructor slot is in the write set with its final value: C {0: 7, 1: 2, 2: 9} and D {0: 5}.
- The slot that was stored and then cleared, and that was absent before the block, gets no operation.
- The account leaves carry the runtime code hashes.

The bug does not reproduce in n42-26. The bundle marks a created account's slots as changed (original value 0), and `push_account_operations` emits every changed slot.

Follow-up requested by n42-58:
- (1) The applied tree's root must equal the root of a fresh tree rebuilt from the executed post-state (every live account and every non-zero slot), built without the operation derivation.
- (2) Mutation test `constructor_slots_with_a_post_constructor_original_fail_the_check`: the originals of the created accounts' slots are set to the constructor's values (that is, read after the constructor ran). C slot 1 then drops out of the write set and the check fails with "C slot 1".

The literal mutation, taking the original from the pre-block state reader, is a no-op here. A created account has no storage before the block, so the reader returns 0, the same value the bundle already holds. The test asserts this too.

## CP1 section 7: no history below the snapshot

Design: a jsonrpsee middleware, `n42_node::cp1_rpc::Cp1SnapshotLayer`. It is the innermost layer of `N42RpcMiddleware` (compat → batches → cp1 → router), so it decides before any provider is read and so reth's zero-hash dummy headers are never reached. With a concurrent batch it sees the batch call by call. With a sequential batch its own `batch` handles it: an untouched batch is forwarded whole, and a touched one is answered entry by entry, in order. A router-level method was considered and rejected: the gating must cover reth's own `eth_*`/`debug_*` methods, which only a middleware sees first.

Bounds (`SnapshotBounds::at(H, hash(H+1))`):
- `number = H+1`;
- `stateFrom = H`;
- `headersFrom = max(H-255, 1)`.

They come from `cp1-anchor.json`, through `Cp1Anchor::snapshot_bounds`. The record gains `next_block_hash`, an optional field written by init. Older records fall back to the anchor block's hash when the QC names P+1.

Behaviour:
- `n42_lowestAvailableBlock` is answered by the layer. On a genesis-synced node all its fields are 0.
- Each gated method has a kind and a parameter index:
  - header methods (`eth_getHeaderByNumber`, `debug_getRawHeader`);
  - block methods (`eth_getBlockByNumber`, receipts, raw block/receipts/txs, tx-by-index, `trace_block`, `debug_traceBlockByNumber`, …);
  - state methods (`eth_getBalance`, `eth_getTransactionCount`, `eth_getCode`, `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `debug_traceCall`, `eth_getStorageAt`, `eth_getProof`);
  - `eth_getLogs` (`fromBlock` and `toBlock`).
- A number below the kind's bound returns -32010 "block below the snapshot", with data `{requested, lowestAvailableBlock, stateFrom, headersFrom}`.
- `earliest` is rewritten to the bound. EIP-1898 `{blockNumber}` objects are handled the same way.
- `0x0` is served for headers and blocks (genesis), but refused for state and logs.
- Requests by hash, tags other than `earliest`, and omitted blocks pass unchanged.

`N42RpcMiddleware` lost `Copy`, since it now holds an `Arc`.

Tests (`cp1_rpc::tests`, 6 in all):
- the bounds;
- refusals per kind;
- genesis;
- the `earliest` rewrites;
- a live jsonrpsee server covering the method answer, the error object, a rewrite and a mixed batch;
- a genesis-synced node.

Ruling (n42-58; CP1 §7 at n42-rs a9a0741b8): on a genesis-synced node, `n42_lowestAvailableBlock.hash` is the genesis hash, because `hash` is always hash(`number`). It is never a zero sentinel. The change:
- `SnapshotBounds::genesis(genesis_hash)` holds zero numbers and gates nothing;
- the node binary now always installs bounds: the CP1 record's bounds, or genesis bounds built from the chain spec;
- the test `a_genesis_synced_node_reports_zero_and_gates_nothing` asserts the genesis hash.

A by-hash request below the snapshot returns null, as confirmed in the same ruling.

## CP1 live start on rs's devnet (2026-12-01, binary f4fca18 alone)

Setup: rs's devnet has n=5; n42-26 is index 4 with keys made for this devnet only. Genesis: chain 1144, hash 0x889a…bc8. Bundle: P=321, anchor QC view 403 on block 322, q=403, headers 66..322. Scripts: `/data/n42-build/cp1dev-n42-26/{start,check}-run1.sh`.

Run:
- **Init.** 03:19:14, 236 ms: 15 accounts, 964 slots, root 0x29a5…b50c, 255 real headers.
- **Start.** 03:19:15. The fleet view read from rs's newest extraData was 523, so the floor was 525 (q+2 = 405). Log: `AM43: effective vote floor 525 … cp1_q=Some(403) journal=Missing`.
- **Catch-up.** Connected to all 4 rs members at once. At 03:19:18 a QC jump to view 524 and range catch-up 321 → 418 (all `new_payload` Valid). Caught up at 03:19:21.
- **Voting.** R1 votes as voter 4 from view 525. Commit votes at 526-528 were suppressed by E7a, because view 524 had timed out. The first commit vote was released at view 529, n42-26's own leader view.
- **Blocks.** n42-26 proposed every 5th view (blocks 423, 428, 433, … on rs's chain).
- **Errors.** None.

Checks against rs member 0:
- Block hash and stateRoot equal for every block 322..434 (113 blocks).
- Constructor contract slots 1, 2, 3: 0x11 / 0x44 / 0, equal to rs.
- `n42_lowestAvailableBlock` = {0x142, hash(322), 0x141, 0x42}.
- -32010 for block 0x5, header 0x41 and balance at 0x140.
- Genesis is served.

Gap found and fixed: real headers 66..320 came back null (never a dummy). reth's header RPC reads a header as a block (`recovered_block`), and init had written no body indices below P. Init now writes empty `BlockBodyIndices` for every real ancestor header. The dummies below `headersFrom` get none, so nothing reads them as blocks.

Verification of the fix: a follower node (no key, no peers) was initialised from the same bundle with the fixed binary. Its headers 66..321 by number equal rs's in hash and stateRoot (256 of 256). By hash also works, `earliest` maps to 0x42, and 0x41 and block reads below 322 still give -32010. The init test checks the readable block's header content and empty body. The Profile-1 hash is applied by the node, not by the provider.
