# devlog-303: a RocksDB write does not wait on the memtable budget (2026-12-23)

## What changed

`patches/reth-rocksdb-memtable-history.patch` creates the write buffer manager with `allow_stall` off. The budget
(512 MiB by default, devlog-197) starts flushes; a write does not wait for it.

## Why

A `WriteBatch` goes into one memtable per column family, whatever its size, so one commit can be large against the
budget. The budget is a signal to flush, not a condition for a write.

Considered: a larger budget; splitting batches, which changes what one commit is.

## What bounds the memory now

`max_write_buffer_number` (2) memtables per column family that wait to be flushed: at that count RocksDB holds writes of
that column family until a flush ends. Batches of ordinary size stay
within the budget, as before. Measured with debug code, one table, memtable memory after each batch:

| Budget | Batches | Most memtable memory | Time |
|---|---|---|---|
| 32 MiB | 50 of 18 MiB | 20 MiB | 2.1 s |
| 512 MiB | 3 of 282 MiB | 300 MiB | 2.6 s |
| 512 MiB | 50 of 282 MiB | 300 MiB | 40.1 s |

The batch itself is held by the caller beside that.

## Tests

`test_large_batches_do_not_wait_for_the_memtable_budget` in reth's `providers/rocksdb/provider.rs`: six batches of 18 MiB
against a budget of 32 MiB, each written within 60 s.

`cargo test -p reth-provider --lib rocksdb`: 100 passed, 1 failed. The failure,
`test_memtable_budget_frees_flushed_memtables`, is the same without this change in a debug build: it allows two flushed
memtables of 2 MiB and finds 4 KiB more. It is left as it is here.

## On merge

The patch set has the same 23 names, sha256 `9cd4667e90964403056d762286c8326d73131b3c068a770372826d3dfab02b61`, and
the source listing is `8f280c845d23a7771e5de31c05db962b808b54f2f5b46a06718bb8381d976987`. The
adapted source of main is `.artifacts/reth-stall/reth` from then on; `.artifacts/reth-p23/reth` carries the earlier patch
and `check-reth-source.sh` refuses it.
