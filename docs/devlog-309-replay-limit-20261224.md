# 309 — the replay limit of the QMDB store is four million blocks (2026-12-24)

## What it bounds

The branch-state store has a fixed base: genesis, or the block of an imported snapshot. Every block after it stays in the
log `gov5_qmdb_branches.wal`, and every start replays the log from the base. `DEFAULT_QMDB_REPLAY_DEPTH` is the number of
blocks a branch may have above the base. A block whose parent is deeper is refused with `ReplayDepthExceeded`, live and
after a restart, so the limit is also the life of a data directory. It was 1,048,576 and is 4,194,304 now.

With limit n the last block that goes in is n + 1 above the base. A restart there opens the store, and no further block
goes in. The files hold nothing of the limit: the same directory opens with a higher one and goes on.

## Cost

It grows with the blocks a directory holds, not with the limit:

- about 300 bytes of memory for each block, for as long as the store lives;
- its record in the log, 0.6 to 1.5 KB for a block with few transactions;
- some 90 microseconds of a start for a block with 20 writes: 50 to 60 for opening, which checks every stored root, 35 for
  the first block after it, which replays them again. Measured with the store alone and 1,048,576 blocks: 58 s to open,
  37 s for the first block, a log of 1.6 GB, 2.5 GiB of memory at the highest.

## One value

The start of a Profile 1 node took the limit as an argument through three functions. It now stands in the store's
constant only: `load_profile1_execution_base`, `load_profile1_cp1_base` and `open_cp1_qmdb_store` have no such argument,
and Profile 1 accepts no variable for it. The other modes keep `N42_QMDB_REPLAY_DEPTH`.

Not touched: the range catch-up's `max_window` is the same number, but it counts how far a peer's height may be ahead of
this node before a claimed height is ignored. It has nothing to do with the store.

## Tests

- `the_replay_limit_holds_live_and_after_a_restart_and_can_be_raised`: limit 4; at the limit, one over, a restart at both,
  and the same files with a higher limit.
- `the_default_replay_limit_is_four_million_blocks`: the value itself.
- `a_profile1_start_uses_the_default_replay_limit` and `cp1_init_writes_a_datadir_the_node_starts_from`: the store that a
  start from genesis and one from a snapshot open has this limit.

## Next

Folding: write the state of an old committed block as the new base and drop the records below it. Then the log, the memory
for it and the time of a start stop growing, and the limit is only a guard.
