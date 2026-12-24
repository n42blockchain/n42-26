# devlog-313: a new static file whose `.conf` is missing (2026-12-24)

reth patch 25, `patches/reth-static-file-unfinished.patch`. The change is the one n42-rs made
(108895016..681aa1af2), brought over unchanged.

## Decisions

- **What is set aside.** At a read-write open, the last data file of a segment without a `.conf`, if it
  has no row, its `.off` is not longer than a fresh one, and its `.csoff` is absent or empty. The data
  file and its `.off` are renamed to `<name>.aside`, not deleted, with one WARN. The next block makes
  the file anew.
- **What is still refused.** Any other data file without a `.conf`: one with rows, one that is not the
  last of its segment, two at once, a change-set file whose `.csoff` tells of blocks, and a file that
  cannot be looked at.
- **Only under the write lock.** The call is in `StaticFileProviderInner::new`, after the lock of the
  directory is taken. To a reader such a file may be the one a running node is just making, so a
  read-only open renames nothing. The start check of the BLOCKHASH window opens read-only; when it
  cannot read the files it leaves the decision to the check after reth opened them.
- **A new jar takes nothing over.** nippy-jar's `create_or_open_files` removes an old `.conf` and
  resets an old `.off` before it makes the data file. An interrupted delete leaves both.

## Details

| Place (reth) | Content |
|---|---|
| `storage/provider/src/providers/static_file/n42_unfinished.rs` | the rule; tests in `n42_unfinished_tests.rs` |
| `storage/provider/src/providers/static_file/manager.rs`, `mod.rs` | the call, the modules |
| `storage/nippy-jar/src/writer.rs` | `create_or_open_files`; tests in `lib.rs` |

Differences from the n42-rs text: the nippy-jar files are reth's own (`crates/storage/nippy-jar`), not a
vendored copy; the tests stand at the end of the test module; the comment line above the modules is
written once here.

## Checked

- The tests of the patch, 13 in all, run with the whole suites of reth-nippy-jar and reth-provider.
- A release build as one member on a throwaway chain, all six `--static-files.blocks-per-file.*` at 50, a
  block every 60 ms with storage-writing transactions, five runs side by side. 400 times SIGKILL at a file
  boundary (as soon as a new file appears, up to 12 ms after it, or at a random moment near it), each
  followed by a plain start: 400 good starts. 154 of the kills left a new file without its `.conf`, 429
  files in all. After each start the blocks from 4 below to 2 above the boundary were read: hashes linked,
  the ones read before the kill unchanged, every receipt there.
- The case made by hand (new empty files without `.conf`, with no `.off`, an empty and a fresh one): the
  member starts and crosses the boundary.
- Not covered: a power loss, where data the kernel has not written is gone too, and files of 500,000 blocks.

## Status

The adapted reth source must get this patch together with the lock file.
