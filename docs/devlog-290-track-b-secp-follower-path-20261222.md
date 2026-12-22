# devlog-290: track B, plain secp256k1 transfers — from the pool to the follower (perf/n42-26-e1, 2026-12-15 to 12-22)

Perf branch only. Every switch named here is off by default. Track B sends plain secp256k1 transfers (18,750 senders, 190,476 per
block, 7 nodes on one box) and drops no signature check.

> Label of every figure below: non-Profile-1 genesis: no header seal, next block built ahead of its view, AM35 block journal off; not a
> Profile-1 figure. The legs set `N42_BENCH_NO_HISTORY_INDICES=1`, but the reth patch behind it was not in the binaries: account and storage
> history were written and the figures carry that cost.

## 1. Results

| leg | change | loaded mean TPS | best 30 s | state |
|---|---|---|---|---|
| TB7 | x8 recovery on import, skip the sealed parent's pool transactions | 172,282 | 165,079 | replay clean |
| TB13 | senders ahead of the block (`N42_TB_BATCH_AHEAD`) | 167,411 | 211,000 | replay clean |
| TB17 | pool-wedge fix (devlog-285) | 171,957 | 184,625 | replay clean |
| TB18-TB20 | client: 32 connections; group depth 2 and 4 | 172,724 / 173,452 / 173,077 | 183-184k | replay clean |
| TB21b | 625-transaction batches on 30 connections | 169,683 | 177,188 | replay clean |
| TB22c | TB21b's node with the profiler on, depth 1 | 174,419 | 187,833 | replay clean, not a baseline |
| TB23 | direct frames, no pool | 193,312 | 209,524 | **void**: memory watchdog, replay too short |
| TB23ma / TB23mb | persistence diagnostic, half size | — | — | never a TPS result |

Loaded mean = transactions in loaded blocks / (last - first loaded commit). TB13's window is far above its mean because the leg slowed
quarter by quarter under memory pressure.

## 2. Decisions

- **The pool is bypassed, not sharded (17b803c1, `N42_TB_DIRECT_FRAMES=1`).** TB18-TB21b moved the client's batching, connections and depth and
  accepted stayed at 170-174k tx/s. reth's `add_transactions_with_origins` holds one write lock for a whole batch, about 5.9 us per transaction.
  A batch whose senders this node recovered is now checked against a next-nonce book, kept as a frame and queued for the builder. The queue
  is bounded; a batch that does not fit or has a nonce out of order is refused whole; the builder still executes every transaction.
  Alternatives: a cheaper insert under the same lock (keeps the bound), a pool sharded by sender (the largest change).
- **A block's transaction list goes ahead of its proposal, its header does not (f840439a, `N42_BODY_AHEAD=1`, D1a).** Followers cannot start
  on N+1 because the leader holds it until N's round ends. Sending the sealed block early would break the publish permit (a leader must
  never publish two blocks for one view). The message carries frame roots and runs only, so nothing in it can be voted on or imported. A follower
  uses the prepared list only when the block's transactions are the same byte for byte. Not measured in a fleet yet.
- **Parallel account history (`N42_PARALLEL_ACCOUNT_HISTORY=1`, already in the reth patch set).** See 3.
- **Recovered payload split on the worker pool (3666a2f3, `N42_RECOVER_SPLIT_PARALLEL=1`).** Offline about 12 ms of a full block's 51.

## 3. What limits it

1. **Pool insert**: gone with direct frames (TB23: the queue stayed full, node0 built in 172.5 ms).
2. **Follower import**: 665-710 ms median per full block in TB23ma/mb, against a period of 860-892 ms. This is the binding limit.
3. **Persistence**: 795-825 ms per block, i.e. a ceiling of 231-240k TPS. 87% of it is reth's account history, one point read, append and put
   per touched account, serially. It is not the disk: moving three nodes to a second NVMe took 1-4% off. When the queue reaches the threshold
   (8 blocks) followers stall; all 165 gaps over 0.3 s in TB22c and TB23 lie in a sample in which the backpressure timer grew.
   Offline, on 148 blocks of a real run: 597 ms serial, 162 ms in parallel (16 threads); node, serial and parallel tables are identical
   (2,018,774 shards, f11be27c). In a fleet it shares cores with the import, so expect more than 162.
4. **Memory**: TB23's projection was wrong (at most 88 GB against 103). reth's persistence threshold counts blocks, so full blocks hold
   about twice the transactions in memory.

## 4. Problems and what was learned

- **A switch that did nothing.** `N42_BENCH_NO_HISTORY_INDICES` only logs that it is set; the patch was missing from every binary after 12-14. A
  binary with the patch holds the switch name a fifth time, which is how the binaries were checked. A switch must be proved by its effect.
- **Empty child blocks (TB6).** The child on a sealed parent took the parent's still-pooled transactions first; all failed as nonce-too-low.
  `N42_BUILD_SKIP_PARENT_TXS=1` passes over them.
- **Pool wedge (TB16)**: fixed on main, devlog-285.
- **Metrics that matched nothing**: reth exports with a `reth_` prefix. The first diagnosis (wrong ports) was itself wrong.
- **Follower stall after a restart (TB15)**: catch-up stopped at its own head. Not reproduced on Profile 1 with empty blocks; open.

## 5. State

- [x] Pool bypass, D1a, parallel split, history bench: coded, unit-tested
- [ ] TB23b (full size, parallel history, journal on) and TB23bo (journal off): queued
- [ ] TB24 (D1a), TB25 (parallel split): one leg each
- [x] D2 and the registry key reuse: coded, unit-tested, default off (section 6); one leg each after TB25

Cost not in the figures: one header seal 0.38 ms (leader) and one seal check 0.92 ms (each follower) per block, measured offline (a50dd79e).

Raw notes: `/data/n42-build/perf/n42-26/TB*-*.md`, `DESIGN-follower-chain-20261222.md`, `HISTORY-SWITCH-CORRECTION-20261222.md`.

## 6. D2 and the registry key reuse (2026-12-22, not measured)

- **D2 (`N42_IMPORT_AHEAD=1` on top of `N42_BODY_AHEAD=1`).** N+1 arrives only after N is imported, so there is nothing of N+1's import to
  overlap except its transaction list, which D1a already brings. The list's transfer batches run on a read-only copy of the accounts N's execution
  left, laid over N-1's state, while the engine still finishes N. The import adopts the run only when the bytes, the parent and the environment match,
  all transactions are direct transfers, and the engine's first answer to N was VALID. Otherwise the run is dropped and nothing of it was filed.
  Alternative rejected: filing N's output before the engine's answer (a refused N would then leave a trace). Refused on Profile 1.
  Files: `n42-execution/src/ahead.rs`, `parallel_build.rs` (`ImportRun`), `n42-node/src/el/import_ahead.rs`, `recover_ahead.rs`.
  Expected at most 110-125 ms per block; that is arithmetic from offline splits, not a measurement.
- **Registry key (`N42_ROOT_KEY=reuse|parallel`, default serial).** The root job hashes the transactions serially, about 74 ms of a full block, for a
  key the import's executor already made. `reuse` takes that key. The hashes are then not made on the engine's copy, so a later reader
  may pay for them: the leg has to look at persistence too. File: `n42-node/src/import_keys.rs`.
- **Problem found by a test:** a dropped run was cancelled only when the worker pool freed it, so a busy pool let it work on for nobody.
  It is now cancelled at the drop. The run was already out of reach, so no block could have used it.
- **WAL frame beside the root compute (`N42_WAL_FRAME_OVERLAP=1`).** A commit of 4096 operations or more encodes its QMDB frame on a second thread
  while the root is computed. The frame names the header's root, so it is used only when the computed root is that one; the write and fsync stay
  where they were, after admission. A thread that does not start leaves the encoding to the old place. The test compares the WAL bytes of both ways.
  File: `n42-node/src/qmdb_state_root.rs`.
- Next: reuse of the decoded transactions (done in section 7, without a reth patch).

## 7. The payload conversion (2026-12-22, offline only)

- **Where the time goes.** 190,000 legacy transfers, 8 rayon threads: `payload-convert` takes 28-32 ms with the transactions root filed (106-117 ms
  without). About 15 ms is one thread gathering 336-byte transactions out of the workers' lists (`collect::<Result<Vec<_>, _>>` is not indexed);
  the decoding itself is 5 ms. The fork and pre-execution checks are under 2 ms together. The live 40-43 ms wait is longer than this bench explains.
- **`N42_PAYLOAD_CONVERT=parallel|reuse` (default off).** `parallel` decodes each transaction into its place (5-7 ms in all). `reuse` takes the
  list the parallel import decoded, if it was decoded from exactly the payload's bytes (about 1 ms), else it decodes. Both run upstream's own
  fork-check functions in upstream's order; the native hash is still checked over the rebuilt header. File: `n42-node/src/payload_convert.rs`.
- Alternative rejected: patching the collect in reth. It would save the same 15 ms but not the decoding, and needs a new patch in the set.
- Bench: `cargo test --release -p n42-node --lib convert_cost -- --ignored --nocapture`. Raw notes: `CONVERT-SPLIT-20261222.md`.
- **Problem found: one hash, two lists.** Upstream's conversion reads a filed transactions root by block hash only, so a payload with the
  same hash and another list passes while the root is filed. On H2 the leader's own block is in the tree first, so the wrong body is answered
  Valid but not stored. A leader outside H2 broadcasts before its own newPayload, so there a peer could win the race and have a body stored that
  does not match the header (from the code, not reproduced on a node). `parallel` and `reuse` now file the raw list with the root and use the
  root only for that list (under 1 ms); the off mode is unchanged. The case table and a minimal fix for the pin are in the raw notes.
- Next: a leg with `N42_PAYLOAD_CONVERT=reuse`, reading `n42_payload_convert_total{source}` and `await_convert`.
