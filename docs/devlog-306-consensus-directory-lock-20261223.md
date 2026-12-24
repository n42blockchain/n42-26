# devlog-306: one process per consensus directory (2026-12-23)

## What changed

The node takes an exclusive `flock` on `process.lock` in `N42_DATA_DIR` before it reads or writes anything there, and
holds it until the process ends. `n42-init-snapshot` holds it while it writes a node directory. When another process
holds it, the start is refused and names the directory
(`n42-consensus-service/src/dir_lock.rs`, called in `bin/n42-node/src/main.rs`).

## Why

The directory holds the vote log, the durable lock and the snapshot: the record of what the node's key signed. reth
locks `--datadir`, a different directory, so the consensus directory has a lock of its own.

- A kernel lock, not a file with a process id: it ends with the process, also after a KILL, so there is no stale file
  to delete, and taking it is one step.
- The handle is left open on purpose. No owner in the program has to outlive the users of the record.
- A filesystem without file locks is refused, with that reason.

## Operators

- One process per consensus directory, whatever `--datadir` and the ports are.
- `process.lock` may stay where it is. Do not delete it while a node runs: a second process would lock a new file.
- The lock is on one directory. It says nothing about a copy of it, and a copy of a vote log is never put to use.
- `scripts/local-testnet.sh` now gives each validator its own consensus directory.

## Tests

`dir_lock::tests`: a second process is refused, also some time after the first took the lock; after a KILL the next
one takes it at once although the file is there; a directory that does not exist yet is made and held.
`cp1_init_needs_the_consensus_directory_to_itself`; `the_consensus_directory_is_locked_first` (order in `main.rs`).
