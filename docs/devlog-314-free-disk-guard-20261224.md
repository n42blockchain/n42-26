# devlog-314: the free disk space is watched (2026-12-24)

A node watches the free space of every file system it writes to and ends in order while there is still
room. `--n42.min-free-disk <size>` sets the limit (default `5GB`; units K, M, G, T, decimal; `0` turns it
off, with a WARN at every start). It is an option and no environment variable, so Profile 1 takes it too.

## What is checked

- Every 5 s, on the thread `n42-disk-guard`: free bytes and free inodes (at least 10,000), each file system
  once. Watched: `N42_DATA_DIR`, reth's data directory with `db`, `static_files` and `rocksdb`, and the
  files behind stdout and stderr. The debug log's directory only warns.
- Below 4 x the limit: a WARN every 10 minutes. Metrics `n42_disk_free_bytes{path}` and
  `n42_disk_checked_at_seconds`.
- Below the limit in two readings in a row: the node stops.
- At a start, before anything is opened or written: the limit and 1 GB more. Without it the start is
  refused with the line and the code of a stop, and nothing is changed.

## How it stops

1. The vote log takes no record any more that a signature rests on: vote, commit vote, timeout, timeout
   count, vote floor and view entry fail. The lock and the committed head are still written. The key
   signs nothing more either, whether a record is on disk already or not: no vote, Timeout, NewView,
   Proposal or view report, and no seal permit is given.
2. If evidence of a fork is held and not on disk (the divergence flag, the halt evidence, or the file of
   the waiting commits), the node does **not** stop. It stays up, signs nothing, and says so once a minute
   on stderr (`NOT STOPPED: …`). Once the evidence is written it stops.
3. The reason goes to `stop_reason.txt` in `N42_DATA_DIR`, in place and synced, with time, height, view and
   block. The file has its full 4 KB from the start on. Then the line on stderr:
   `STOPPED: disk space: <path> has <n> free, limit <m>; make room and start again, nothing else`
4. The ordinary end, as after SIGTERM; after 60 s the process ends anyway.
5. The same line once more, and exit code 28.

`stop_reason.txt` and the `STOPPED:` line decide what an end was. The code is a help for scripts: an end
that aborts in the teardown has another one. No start reads `stop_reason.txt`; the next start writes
"running since …" over it. Make room and start on the same directory.

## Decisions

- **The vote log carries the flag.** Its records read it, and the engine asks it where the key signs
  (`VoteLogWriter::signing_closed`): a signature whose record was written before needs no new one.
- **Evidence counts as unwritten from before its first write**, so the node does not stop during it.
- **The reason before the teardown**, so that it is there however the teardown ends.
- **`_exit` at the end**, without the destructors of statics.
- **No `eprintln!` and no log line once a stop is decided**: both can fail on a full disk.
- **The guard keeps no store open.** It holds the evidence and the consensus state by weak references, so
  the stores are closed by the ordinary end.

## Details

| Place | Content |
|---|---|
| `crates/n42-consensus-service/src/disk_guard.rs` | the option, the readings, the stop |
| `persistence.rs`, `FileVoteLog::with_no_records` | records that fail once the flag is set |
| `halt.rs`, `committed_head_resolver.rs` | whether evidence is held and not written |
| `bin/n42-node/src/main.rs` | the check before a start, the thread after the directory lock, the end |

## Checked

- 13 unit tests, among them: one and two low readings; every signature of the engine with the vote log
  closed (vote, commit vote, timeout, NewView, proposal); evidence held by the halt, by a found fork and by
  a waiting commit; an output that always fails; an abort in the teardown and an ordinary end, each in a
  process of its own; a reader that hangs. Nine removals of the code under test each turn a test red.
- What needs no new record: a reserved Proposal with the leader's own vote, its seal permit, the Timeout
  given again for an earlier view, and a view report.
- A release build as one member on a throwaway chain, the limit set just below what was free and a file
  of 14 GB put beside it: ended with code 28 after 8.7 s, reason file and both lines there. A start without
  room: code 28 and the 112 files of the directory unchanged. With room again the same directory went on
  from its height. SIGTERM: code 0 and no `STOPPED:` line.

## Limits

- A thin volume whose pool is full, and more than the limit written within ten seconds, are not seen.
- A real file system that is filled to the last byte was not tried; the full disk is made in the tests by
  readings and by files that cannot be created.
- The height is `unknown` where the committed block's native header is not in memory.
