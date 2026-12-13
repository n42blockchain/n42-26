# devlog-282: E=1 build path — 1.17M to 1.5M TPS (perf/n42-26-e1, 2026-12-11)

Perf branch only. Every switch below is off by default, refused without `N42_BENCH_UNSAFE=1`, and not for main. Full numbers, legs and stage budgets: `/data/n42-build/perf/n42-26/E1-BUILD-PATH-20261211.md`.

## 1. Design decisions

- **Profile first, then cut.**
  - Each stage was timed in code (`perf` is not available: `perf_event_paranoid=4`).
  - The EVM stage was profiled by segment (`N42_BATCH_PROFILE`).
  - The orchestrator loop was profiled by select arm (`N42_ORCH_ARM_TIMING`).
  - Both showed that the serial work around the batches, and the time after the build, set the cycle. The batches themselves (17 ms wall) did not. So rs-style flat reads were not taken: about −6 ms wall for the work.
- **Late work beside the root job, not a second root batch.** The QMDB root depends on applying the sorted ops in one batch, so a two-batch apply was ruled out. Instead, the executor finishes as soon as the run's hashes are recorded, and receipts and the body are made while the root job runs (`N42_EARLY_FINISH`).
- **The child build at seal already existed** (build on output, started on OwnBlockSealed). Only the yield after sending that message was missing; no new protocol rule.
- **Rejected:**
  - receipts on their own thread (`N42_DEFER_RECEIPTS`): no gain, competes with the root job;
  - validation copies after the permit (`N42_E1_COPIES_AFTER_PERMIT`): no gain on top of the yield;
  - the precheck chunk: worse.

## 2. Implementation

- `n42-execution`:
  - `batch_profile.rs`.
  - `commit_detached_with`: one parallel pass for hashes, fees and receipts.
  - `commit_detached_late` + `LateReceipts`.
  - `parallel_common::{set,take}_pre_partition`.
- `n42-node`:
  - `parallel_payload.rs`:
    - one-pass commit;
    - `Detached.late_body` and `DetachedReceipts::Late`;
    - the provider dropped off the build thread;
    - the tail-walk skip.
  - `prefix_ahead.rs`: groups computed ahead.
  - `frame_queue.rs`: `FrameQueue::revert_from(n)`.
  - `payload.rs`: `N42_FRAME_REVERT_STALE` at build entry.
- `n42-consensus-service`:
  - `BroadcastHead::decode` (head-only bincode decode, payload borrowed);
  - `N42_E1_YIELD_AFTER_SEALED`;
  - `ArmTimer` and `N42_EMIT_TIMING` logs.

## 3. Problems and fixes

- **18 ms at the builder's return.** Dropping the parent's state provider (an overlay holding the last reference to an output) ran on the build thread; it now runs on its own thread.
- **The orchestrator decoded the leader's whole 29 MB own copy** to read three fields: 37 ms of loop time per block.
- **Late child build.** The emit task serialized for 27 ms after sending OwnBlockSealed without yielding. The orchestrator sat in that worker's LIFO slot, so the child build started ~30 ms late.
- **Frame-mark gap, found by the discard test.**
  - After a failed parent view, the replacement build walked past the discarded parent's and child's marks and could offer a sender's later nonce first.
  - Fix: `revert_from`.
  - On main and the pin this is unreachable in the Profile-1 shape: the frame queue is opt-in and fed only by native ingest.
- **60 s trailed 30 s because of the load generator,** whose ingest fell from 1.55M to 0.9M/s after ~52 s. With 32 connections and 7000 frames, 60 s ≈ 30 s.
- **Process rule:** builds during my own legs contaminated two legs, which were discarded. Since then, no cargo commands run while my legs run.

## 4. Status

| milestone | commit | 30 s | 60 s |
|---|---|---|---|
| checkpoint | — | 1.17M | — |
| B + yield | 37e21406 | 1,327 / 1,441 / 1,448k | 1,308 / 1,387 / 1,390k |
| early finish + revert | 13f59c81 | 1,537–1,549k | 1.42–1.44M (load-limited) |
| partition ahead | 89463959 | 1,524 / 1,530 / 1,530k | 1,498 / 1,521 / 1,508k |

At 89463959: build 101 ms, interval 128 ms ≈ the ingest rate. The load is now the bound.

## 5. Next

- A faster load generator, to find the node's own ceiling (the build has ~15 ms of headroom per cycle).
- Main candidates, to request through the normal path:
  - the head-only feedback decode;
  - the yield after OwnBlockSealed;
  - `revert_from`, if main uses the frame queue with build-ahead.

## 6. Ceiling run: ingest timing and push located (3712e26a, 137f23cc)

- **Design:** `N42_INGEST_TIMING` times each native frame by stage.
  - It showed the frame-queue push taking 8–9 ms per frame: a store lookup of the frame's hashes held inside the queue lock.
  - `FrameStore::insert_located` returns the places the insert files the transactions under.
  - `FrameQueue::push_located` uses them and holds the queue lock only for the queue (`N42_PUSH_LOCATED`, off by default). A transaction keeps the place of its first frame, so the result equals the lookup.
  - A test compares both pushes, including a transaction mined before its frame arrives and one shared by two frames.
- **Problem:** smaller frames (500) and more connections lowered ingest. The cost was per frame inside the node, not in the generator.
- **Result:** 30 s 1,549/1,600/1,568k, 60 s 1,556/1,597/1,571k, against control 1.42M.
  - The node is now the bound: the pool is at its high-water mark and frames are deferred.
- **Next:** the ≥3M plan is in `/data/n42-build/perf/n42-26/E1-3M-NOTE-20261211.md`:
  - ingest store index sharding;
  - flat account table;
  - per-shard root;
  - serial edges and post-build.

## 7. M4: ingest ≥3.5M/s (da674bc1, acad7800)

**Design:** the ingest probe lets every frame in (raised high water, large store), so its accepted rate measures the ingest alone while the chain keeps building.

**Problems found:**
- The store's `retire` scanned the retired roots once per unbuilt frame under the write lock. It now uses a set, and takes frames off the front first. Eviction checks only the front, since `unbuilt` is a subsequence of arrival order.
- The transaction index (hashbrown) doubled under the write lock, which stopped the ingest for about a second per doubling. `N42_FRAME_STORE_RESERVE_TXS` (default 0) reserves it up front.

**Result, 3 legs:**
- steady median 3.75 / 3.76 / 3.76M tx/s from second 5;
- run average 3.33M including the 4 s page-fault ramp of the fresh reserved table.

**Next (M5):**
1. Time the ~19 ms of the run not yet attributed to a phase.
2. Per-shard root.
3. The flat account table moves to M6, because it shortens only the 19 ms batch phase.

## 8. M5: slots ahead and root operations early (100ba4f8, 9de8abfd)

**Design:**
- `N42_SLOTS_AHEAD`: the run's ~190k per-candidate slots are made on a background thread for the next block. They were 15 ms of fresh-page writes on the build thread, the "unattributed" part of the run.
- `N42_ROOT_OPS_EARLY`: the shards' QMDB operations are derived and sorted from the end of the run.
  - At the finish, `gov5_block_operations_from_early` replaces the accounts the executor decided, then adds the restored rewrites and the system caller's leaf.
  - `ShardedBlock` holds its `ShardedOutput` in an `Arc`, so the early job can read it.
- Rejected: applying the shards' operations to the tree early. The tree assigns slots in operation order, so the root would change.

**Tests:**
- a differential test of operations and root against the whole block (system caller's leaf on and off, restored slot);
- sharded and builder integration tests with the switches on.

**Result:**
- 30 s: 1,981 / 1,924 / 1,975k; 60 s: 1,968 / 1,940 / 1,965k (control 1.65–1.69M before slots ahead).
- Stop line 1.8M cleared; target 2.1M not reached.
- The cycle is 97 ms: build 77 + post-build ~20.

**Next (M6, approved in principle):**
- flat account table;
- commit and collect;
- the post-build tail (built → asked p90 22 ms).

## 9. M6 step 1: the post-build tail (49bfec79, d597ad8c, 77127ef6)

### Design

The next own block asks for its proposal permit after the parent's ExecutionReady. That follows the own-block insert, which waits for the materialize thread: ~96 ms single-threaded, equal to the cycle.

Stage timing (49bfec79, `materialize_timed`) put 71 ms in cloning the 64 batch bundles and merging them one after another.

Two changes, both off by default:
- `N42_MATERIALIZE_PARALLEL` (d597ad8c): `ShardedOutput::merged_batches` takes the merge from the shards' index.
  - Each account's merged entry is copied with one task per shard.
  - The shared accounts take their debits from the conflicts.
  - The revert sets stay in batch order.
  - `MergedBatches::assemble` sorts them as `BatchMerger::finish` does.
  - Alternative considered: fold the shards straight into the residual bundle. That needs the fold's ordering rules twice, so it was dropped.
- `N42_CONVERT_AHEAD` (77127ef6): the prefix-ahead job also converts its candidates to the block's transactions, in the run's slots (`Collected.converted`). The build starts from those slots, and any candidate added later is converted in the run as before.

### Tests

- `the_merge_from_the_shards_equals_the_batches_merged_in_order`: the merge and the folded bundle (state, reverts, sizes) equal the batches merged in order, with ≥200 conflicts.
- clippy and lib tests pass (583/178/395/38).

### Measurements (3 + 3 legs, interleaved)

| | build | materialize | child start p50 |
|---|---|---|---|
| without | 90 ms | 100 ms | 104.5 ms |
| CA | 78 ms | 65 ms | 94.3 ms |

The materialize is off the cycle: in CA the child build starts 13 ms after the parent's finish.

### Problems

- **Box drift.** From ~03:30Z the unchanged flood ran 79.01 s instead of 72.01 s (1.77M/s against 1.94M/s). All legs became supply-bound at a 106 ms mean interval, so no TPS A/B is valid.
  - Suspected cause: memory fragmentation after 4.5 days of uptime (compact_stall 2.4M, kcompactd active).
  - run-leg.sh now records the vmstat and buddyinfo counters.
  - RULES.md now asks for a calibration number per slot.
- **Stale run directories.** The MP legs refused to start because run directories of the same name existed. Leg labels must be new in each slot.
- **Slot discipline.** Builds moved out of slots: `e1-build.sh` builds, and `e1-slot2.sh SKIP_BUILD=1` only measures.

### Next

- Commit-stage split under `N42_BATCH_PROFILE` (commit 8–10 ms, collect 7 ms).
- Then the flat account table.
- TPS checkpoint once the box is back at its calibration.

## 10. M6 steps 2–3: commit infos, early publish, segment timing (6ba833d6, d37841ab, 1336847a)

### Corrections to section 9 (healthy Q slot, 12-12 11:22Z)

- The materialize does not set the cycle; the parent's tail runs off the path. Parallel materialize fixes the built→asked p90 tail (21 → 10 ms).
- Convert-ahead has no build gain on a healthy box. The drift-slot gain was the baseline losing its partition-ahead to a shallow pool.

### Design

- `N42_COMMIT_PARALLEL_INFOS` (6ba833d6): the late commit makes hashes, types and the fees' sum on the build pool, and the executor keeps the hash list (`commit_detached_hash_list`). Commit 10 → 8 ms.
  - `commit_detached_late_as` takes the mode as a parameter, so one test runs both ways.
- `N42_PUBLISH_AT_FINISH` publishes a sharded own block for its child before its validation.
  - First tried at the builder's finish. Rejected: the block is re-keyed by the leader's normalisation, so the child waits on another hash.
  - Then tried at the start of `new_payload` (d37841ab). It ran on the emit's path and cloned the 28 MB payload to rebuild a header (+3.7 ms).
  - Final (1336847a): `ExecutionLayer::publish_own_block` (default no-op) is called in the emit after the normalisation. The reth layer rebuilds the header with the payload's transactions taken out and put back.
  - An insert that refuses the block withdraws it (`build_on_output::withdraw`).

### Segment timing

The cycle segments come from five log events: build thread started, builder entered, finish, child built, permit asked.

| segment | S (base) | SFC (both switches + COPIES_AFTER_PERMIT) |
|---|---|---|
| thread→entry | 3.9 | 0.2 |
| finish→built | 4.0 | 4.1 |
| built→asked | 7.6 | 3.5 |
| asked→thread | 0.9 | 0.9 |
| **sum** | **16.4** | **8.7** |

### Problems

- **Box drift persists.** The flood took 79 s instead of 72 in every slot after 12-12 11:22Z, even after the owner's cache clean. While supply-bound, the saved time reappears as build time, so TPS can't show the gain.
  - Fragmentation suspected (thp_fault_fallback rising, kcompactd busy with 106 GB free); compaction suggested to the owner.
- **Slot etiquette.**
  - Builds outside slots kept racing other sessions' locks; they are now done in-slot or with an abort-on-lock watcher.
  - A waiter deadlock with rs (3 h): waiters now yield only to older WAITING files (`wait-turn.sh`).
- **Missing test crate.** n42-execution was missing from the slot test set; added.

### Next

- A healthy slot for the cycle/TPS A/B of the full flag set.
- The flat account table: batch parent reads 125 thread-ms of the ~20 ms groups phase.

## 11. M6 steps 4–6: frame-store cap, build threads, QMDB root job, finish (4d5ee17a, 91ef21c3, 9510bdea)

### The "box drift" was the frame store

- Floods had stuck at 1.77–1.94M/s with two modes (72 s vs exactly 79.01 s for 140M transfers). The cause was not the box.
- FrameStore holds 4,096 frames by default (`N42_FRAME_STORE_FRAMES`). It fills ~2 s into a flood. From then on each insert evicts the oldest frame inside the store's write lock: 1,000 index removes and 1,000 inserts, ~0.5 ms exclusive per frame.
- M4 runs had set a large store, but the run scripts from M5 on had lost the two settings. Every run script now carries `N42_FRAME_STORE_FRAMES=150000 N42_FRAME_STORE_RESERVE_TXS=150000000`.
- With the store unevicted the pool stays deep, the ahead jobs rarely miss (1–3%), and the node is the bound again. M6 checkpoint (slot W, 1336847a): base 1.86M → full M6 set 2.04M at 60 s.

### Design decisions

- **Build pool past 32 threads (4d5ee17a).** `build_pool` was clamped to 32 threads while `batch_groups` makes up to 64 batches, so the batches ran in two rounds. The clamp is now 128; 64 threads make the batch phase one round (groups 22 → 16 ms).
- **QMDB root job (91ef21c3).**
  - The ordered apply grew its undo record by doubling inside the store lock. It is now reserved once, by exact counts, so the prepared candidate's byte charge cannot grow.
  - The existing `N42_QMDB_INDEX_THREADS` / `N42_QMDB_LEAF_THREADS` settings (default 8) were measured at 32 / 16.
  - `qmdb_leaf_tree::apply_profile` and the example `qmdb_block_profile` time the stages. Synthetic: 17.5 → 11.1 ms.
- **Finish (9510bdea).** Two switches:
  - `N42_RECEIPTS_BESIDE` puts the receipts and their root on a thread beside the body move;
  - `N42_ROOT_OPS_ON_BUILD_POOL` makes and sorts the early QMDB operations on the build pool instead of the global rayon pool (8 threads, shared).
  - Both are off by default.

### Problems found

- In the node the root job is not on the critical path at p50: the builder thread's receipts (17 ms) and assembly (7 ms) take longer. The QMDB thread gain only showed in the tail.
- In slow builds (>90 ms), receipts and the root job doubled together. The root job's extra time was its wait for the early operations, which queued on the shared global pool. With `N42_ROOT_OPS_ON_BUILD_POOL` that wait's p90 fell from 23 to 2 ms.

### Status (all legs PASS, same=True; 60 s TPS)

| slot | A | B |
|---|---|---|
| X (threads) | X32 2.00M | X64 2.04M |
| Y (QMDB threads) | Y0 2.06M | Y1 2.09M |
| Z (finish) | Z0 2.06M | Z1 2.09M (best leg 2.14M) |

The build is ~78 ms mean (prefix 39, finish 28–30) and the cycle ~93 ms.

### Next

- The flat account table is dropped from M6: it only shortens parent reads inside 16 ms of groups, ~2 ms of wall time.
- What is left in the build is many 3–10 ms moves of 190k items.
- The structural lever is the serial cycle. The child starts only after the parent's finish and emit (~38 ms). Proposed: execute-ahead, i.e. run the child's batches on the parent's sharded output during the parent's finish, and adopt the run only when its parent, candidates and env match and the finish patch does not touch its accounts. Proposed to the coordinator.
