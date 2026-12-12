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
