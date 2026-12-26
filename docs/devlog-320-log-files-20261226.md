# 320 — log files of limited size (2026-12-26)

The node writes its own log files and rotates them by size. For a member that runs for months:

```
--log.stdout.filter warn
--log.file.directory <dir> --log.file.max-size 200 --log.file.max-files 40
--log.file.filter info,libp2p_mdns=off
```

- `max-size` is in MB. The newest file is `<dir>/<chain id>/reth.log`; older ones end in `.1`, `.2`, … The oldest goes when
  the count is reached, so the options above hold at most about 8 GB.
- The default filter of the files is `debug` (84 MB in five minutes of a loaded seven-member run); give `info`.
- Standard output then holds warnings and errors only. Panics go to standard error: keep both in a file.
- What must outlast the rotation (vote record, halts) is in the consensus directory, not in the log.

Checked with seven members, files of 1 MB, a load of 20,000 small and 200 large transactions and one sender filling the
pool: over four files and three rotations every line of standard output was in the files once (13,907 lines); the same for
a member ended with SIGKILL under load, to its last line. About 12 KB per block at `info` in that run.
