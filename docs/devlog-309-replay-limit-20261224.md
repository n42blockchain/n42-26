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

## A start on a newer base (2026-12-26)

A Profile 1 node that was imported from a snapshot (P) can start on a newer base than P. The limit bounds the blocks
between two starts.

**Exports.** Every 20,000 blocks the running node writes its whole tree to
`gov5_qmdb_branches.bin.rolling.<block>.base.qmdb`: one temporary name, synced, renamed, the directory synced; only then
older exports go. Up to three stay: the new one; the newest that it descends from, because the new one may be too close to
the head at the next start, or be a block the chain leaves; and the base of the running process, the one that was read to
its end. A file that does not read at that moment is not removed, and none is when the directory does not list. The interval counts from the newest export, not from the
start of the process. The one file an earlier program wrote (without a number) is read as well.

**Choice at a start.** The newest export that passes all of this:

1. chain, genesis and height are what the log gives for its block, and its root is the log's;
2. the committed head descends from its block and is 8,192 blocks or more above it. A node whose log does not hold the
   committed head yet takes the end of the longest line, and then the finalized block has to be that far above;
3. Reth's block at that height is the same, the state root the next header carries is the export's, and Reth's head is
   8,192 or more above. This is read before Reth opens its database. If the files cannot be read before Reth has
   repaired them, a block the committed head descends from is taken all the same;
4. the file's digest, and the root computed from its entries.

If none passes, the base is P, whose file is checked against `cp1-anchor.json` at every start and is never replaced. If
the log is longer than the limit above that, the start ends with the reason for each export and writes nothing. (A start
that is refused later, for blocks that do not replay, has already cut off a torn last record, as before.) The log
line `QMDB base of this start` names the block, whether it is an export or P, the blocks above it and the blocks left to
the limit; each export that was not taken has a line with its reason.

**Not changed.** The checkpoint, P's base file and the log stay as they are, so the program before this one opens the
directory as before, as long as P is in reach for it. The log still grows for the life of the directory and is read
whole at a start. Proofs of old state (`qmdb` archive reads) begin at the base in use, not at P.

**A smaller limit for tests.** The feature `test-qmdb-limit` sets the limit to 64, the interval to 16 and the margin to
8. A build without debug assertions does not compile with it.

**The limit still bounds one run.** A node takes no more blocks at the limit above the base of its start; restart it
before. At one block in 8 seconds the limit is 388 days.

**Four members** (test chain, limit 64, 8-second slots, directories with 38 blocks taken over): stops, `kill -9` and starts up
to block 115. A member at the limit goes on after its next start. One chain, no second signature in a view. A member without its export files was refused at its start and its directory was not changed.

**Cost.** The store alone, release build, 20 writes a block, 2,000,000 live entries, a log of 2,000,000 blocks (4.5 GB) and
an export 1,000,000 blocks below its end: 38 s to open and 2.3 GiB of memory at the highest. The check that the blocks
below the base are sound takes 1.9 s for a million of them and 8.5 s for four million in an unoptimised build; it grew
with the square of that number before. With an export every 20,000 blocks the base is 8,192 to about 48,000 blocks below
the head at a start, and reading the log is most of the time.

Tests: `qmdb_state_root/exports_tests.rs`, `stored_chain.rs`.

## Next

Folding: drop the log's records below the base as well. Then the log and the time to read it stop growing.

# The log is cut at a start (2026-12-31)

**Decision.** A start that finds two sound exports cuts the QMDB log down to the older of the two. Only at a start: no
record goes while the node runs, so nothing of this stands in the way of a vote. The older and not the newer one, so that
one damaged export costs nothing. With only one good export the log stays whole. Thought of and left out: a log in pieces
of which the oldest is removed while the node runs. It costs a new format for the whole log and gains nothing as long as a
start is this short.

**What is checked before.** Both exports pass the choice above in this start: chain, height and root as the log gives them,
the digest of the file, and the root computed from its entries. Both lie 8,192 blocks or more below the committed head;
the margin counts from the head, not from the newer export. The read after the sync comes from the operating system's
memory of the file and not from the disk itself.

**Steps.** The kept records go to `<log>.tmp`, which is synced, read back and compared with the old log by the checksum of
every record. Then the checkpoint is written with version 3 (the fields of version 2, then the number of the base), and
last the new log takes the name of the old one. A `kill -9` after any step leaves a directory that opens: a version 3
checkpoint with the old log is a whole state too. A disk that is full while the copy is written leaves the old log; the
start goes on with a warning.

**No way back.** The program before this one refuses version 3. The line `cutting the QMDB log` with the first block, the
last block and the bytes stands in the log BEFORE the cut.

**Queries of old state.** `n42_qmdbArchive*` answers for blocks from the base of the running start on, as before; for
any other block the error names that base.

**Exports.** Up to four files stay instead of three: the one that the log begins at is not removed while the node runs.

**Times.** The store alone, release build, 2,000,000 live entries, 84,000 blocks (a week at 8 seconds) of 400 writes,
exports 44,000 and 24,000 blocks below the end; other work on the computer, files in memory:

| Start | Log before | Log after | Time | Memory at the highest |
|---|---|---|---|---|
| without a cut, twice | 3.54 GB | 3.54 GB | 18.1 and 19.3 s | 1.2 GiB |
| with the cut | 3.54 GB | 1.86 GB | 22.3 s | 1.2 GiB |
| after it, twice | 1.86 GB | 1.86 GB | 12.6 and 13.1 s | 1.1 GiB |

**Found by the tests.** The first form took the base's own record out of the log at every start. That hid a checkpoint
with a record that must not be there, which is refused. It is now taken out only for a moved base or a log that was cut.

**State.** Done, with tests for a kill at each step, a full disk, a damaged export and a single export
(`qmdb_state_root/exports_tests.rs`). The log of a node that is never started again still grows; that is bounded by the
limit above.

# The replay base is a second name of the base file (2026-12-31)

**Decision.** Every start wrote the tree of its base once more, to `<path>.replay.base.qmdb`, so that the running node has a
file that no export replaces. A hard link does the same without writing the tree: the file stays as long as one of its
names does.

**Why the shared file cannot change.** Whoever writes a base file or an export makes a new file under a temporary name and
gives it the name afterwards; nothing opens either name for writing or shortens it in place. This holds for the program
before this one too. Removing an old export takes one name away and leaves the other.

**Steps.** The header of the base file must name the block and root of this start. The link is made as `.qmdb.link`, takes
the name of the replay base, and the folder is synced. After a `kill -9` between the steps the next start makes the link
again. Where no link can be made (another file system, one without links, a full folder) the tree is written as before,
with a line in the log.

**State.** Done, with tests for the shared file, the way back to writing, and a kill after the link and after the rename.
A start with 2,000,000 live entries writes 219 MB less.

## The export's copy comes after the root (2027-01-01, branch `local/export-after-root`)

**Why.** The copy of the whole tree was made inside the root job of the block that asked for the export, so that block's vote
waited for it: 0.7 s with 10 million entries, 1.3 to 1.5 s with 20, 2.8 to 2.9 s with 40, measured on a tree of its own.
The tree's memory doubles until the file is written, as before.

**Now.** The export's thread takes the lock and makes the copy. The commit that asked returns first, and the copy falls into
the time after the vote. The tree may stand some blocks further on by then, so the block, its root and height, the check that
it is durable and the list of the older files are all read under the lock the copy is made under. If the block is not durable
yet, the next commit asks again. One export runs at a time. A block that comes during the copy waits for its end.

The candidate of a block being built is undone in the copy only, and stays in the state for its block.

A panic ends that export with a line in the log. The part under the lock only reads, so the lock stays usable.

**Tests.** `exports_tests.rs`: an export that comes 13 blocks late, and a start after it; commits beside six exports, each file
read back against the block it names; a commit during the copy; a panic before and during the copy; a kill before the copy,
beside the steps of the writing. `prepared_candidate_is_never_written_into_a_durable_base` for the candidate.

**Open.** The index copied by eight threads took 0.12 s with 10 million entries in a model. Not done: with a block every
8 s there is room. To look at again if a run under full load shows the wait.
