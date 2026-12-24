# 308 — every start marks the consensus directory (2026-12-24)

Every start that may sign marks the vote log. There is no way back for the directory.

## What is written

The marker is the fifth field of `vote_log.bin`, bytes 32..40, the field of the journal-open marker (devlog-282) and of
the new-key marker (devlog-294). `persistence::record_started` writes a new log beside the old one, `vote_log.tmp`: fsync,
rename, fsync of the directory. The four fields before it stay as they were. The two older markers go the same way now
(`FileVoteLog::mark_new_key`, `mark_journal_open`; before, they were written in place), through the open handle, so later
records go to the new file.

| bytes 32..40 | written when | meaning beside "started" |
|---|---|---|
| `N42STRT1` | the start found a log with a record | none |
| `N42STRL1` | the start found no log, an empty one, or one that is all zero without a marker | a lost log beside a snapshot while it records nothing; the first record ends it |
| `N42STRO1` | plan `None` without a journal, or the start found `N42OPEN1` | the journal-open marker |
| `N42STRN1` | floor 0 on an all-zero log, or the start found `N42NEWK1` | the new-key marker |

- Place in the start: after the checks of the journal and of the given floor, before the request of the operator's floor,
  the block journal, the header store and the open of the vote log. A start that cannot write it ends. The check against the
  stored blocks comes later, and one that refuses leaves the marker; a start that is refused before leaves none.
- `vote_log.bin` must be a file: a symbolic link is refused, since the rename would replace the link only.
- Files that no rule about signatures reads are touched earlier: `process.lock`, the QMDB base.
- Directories: `dir_lock::take` syncs every directory above the consensus directory, up to the mount point, each time and
  before anything is written there; a member's start does the same for reth's `db`, `static_files` and `rocksdb` before the
  floor is planned. A directory that was just created is durable only with the entry in the one above. A directory that the
  user may not open for reading is a WARN line; any other failure ends the start.
- An observer signs nothing and does not mark. A follower does: its directory may become a member's.
- A marked log is not written again by the next start, only synced.
- The marker changes no rule: every check reads a marked log like the one it was made from. That is what `N42STRL1` is for:
  without it an all-zero log would stand where there was none, and a floor would be accepted at the second start that the
  first one refuses.
- One rule is stricter: an all-zero log without a marker beside a snapshot is a lost record, also when the snapshot records no
  vote. No floor is accepted, and a member of a set with others abstains and collects one. The new-key and the
  journal-open marker say why a log is all zero, so such a log is read as before.
- Two older cases are not handled here; they are to be refused by a later change: a single validator with an empty or
  all-zero log beside a snapshot goes on from the snapshot's view without a floor; and a member's directory that is started
  as a follower while it abstains takes a given floor.
- The collected floor is worked out from the certificates of 2f+1 other members (devlog-292), and a start after a stop at any
  point before it is written abstains and collects again.
- The new-key marker is kept when a floor is written. The first signature and an abstention end it, in the same rename that
  records them; the log then carries `N42STRT1`. Before, any record left a log of 32 bytes.

## Each kind of start

| start | log after the marker |
|---|---|
| ordinary record | its four fields, `N42STRT1` |
| no log, empty log, all zero without a marker | zero, `N42STRL1`; then a floor, an abstention (`N42STRT1`) or a new key (`N42STRN1`) |
| log lost beside a snapshot | the same; without a floor it abstains, with one it is refused before the marker |
| log lost beside a lock | refused before the marker, nothing written |
| floor given | marker, then the request, then the floor over the marked log |
| halted by a found fork | the marker is there from the start that halted; the halt files are not touched |
| second start | nothing changes |
| stop between the temporary file and the rename | the old log; the temporary file is never read and is written anew |
| stop between the rename and the sync of the directory | the old log or the marked one, both whole |
| damaged or cut log, unknown marker | refused, not marked over |

## A whole new chain stopped before its first signature

With floor 0 and the new-key marker in the logs every member starts again and may sign. With logs of 32 zero bytes beside
snapshots every member abstains; a waiting member sends no report, so none collects a floor and the chain stands. Nothing is
signed meanwhile. The runbook has the way out: proof from every directory, then new directories with one common floor.

## For operators

There is no way back for the directory from the first start that got past its checks, and the marker is not to be cut off:
40 bytes in `vote_log.bin` show it. If this version does not run in a directory, the member stays stopped; the ways on are
those for a lost record.

Whatever reads `vote_log.bin` outside the node must take 40 bytes: the four fields are the first 32.

## Tests

`persistence::tests`: `a_started_log_is_read_as_before`, `a_log_made_by_a_start_that_got_no_further_is_still_lost`,
`the_older_markers_have_a_started_form`, `a_failed_started_marker_changes_nothing`,
`a_cut_at_any_step_leaves_the_old_log_or_the_new_one` (the recorded order of the calls, and a stop before each of them),
`the_first_signature_ends_the_new_key_marker`, `an_all_zero_log_beside_a_snapshot_is_lost_at_every_start`,
`a_stop_before_the_new_key_marker_leaves_no_record`, `the_new_key_marker_beside_a_floor_says_nothing`,
`a_link_in_the_place_of_the_log_is_not_marked`, `a_marked_log_is_synced_again_at_the_next_start`,
`a_log_without_a_record_beside_a_lock_is_refused_and_nothing_is_written`; `v14_view_report`:
`v14_1_a_whole_chain_with_empty_logs_beside_snapshots_waits_for_new_directories`; `view_entry_journal`:
`a_started_log_keeps_its_marker_whatever_is_recorded`;
node: `a_start_marks_the_directory_before_it_writes`; `dir_lock`: `every_directory_above_is_synced_and_a_failure_is_an_error`,
`the_real_directories_of_one_filesystem_are_synced`.

State: clippy clean, the tests of n42-consensus-service and n42-node-bin pass; a node run of a whole new
chain of seven members, each killed after its first snapshot, went on from its own logs, and with logs of 32 zero bytes waited
and went on in new directories.
