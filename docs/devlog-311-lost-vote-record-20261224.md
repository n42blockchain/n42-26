# 311 — a validator without a whole vote record (2026-12-24)

What a member does whose vote log is lost, short, or shows no signature of its own. The aim: its key never signs two
statements for one view. The work comes in steps, one section each.

## Step 1: what an import writes into

`n42-init-snapshot` writes only into a node directory that holds nothing a node writes. The list (`NODE_STATE_NAMES`) has
every name now: the lock, the committed head, the commits that wait, the view entry, the timeout count, the evidence of a
halt or a fork, and the block files. A name is compared up to its first dot, so a temporary file and a copy that was moved
aside count as well. A directory that cannot be read is refused; one that is not there is empty.

- The directory is looked at before the marker of the import (devlog-312) is written, and again under the directory lock.
- `process.lock`, `epoch_schedule.json` and the execution layer's own directories say nothing about a key.

Not chosen: an import that needs a wholly empty directory. The epoch schedule is an input that people put there before.

Test: `cp1_init_refuses_every_file_of_a_node`. It takes the names from the writers (vote log, floor request, lock, view
entry, halt, block journal, header store), so a new file of theirs is asked for.
