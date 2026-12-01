# Devlog 222 — CP1: streaming FMT_03_TOMBSTONE reader into the split QMDB tree

Date: 2026-11-30. Branch `feat/cp1-fmt03` from main fdf5d6f.
Spec: n42-rs `docs/CP1_CHECKPOINT_START.md` at 2b10bfa45 (n42-26's review applied), section 5. Vectors: rs 76518b080 (manifest as of 759df0511), `crates/n42/twig-core/testdata/cp1/`.

## Why

CP1 lets a Profile-1 member start at a committed height H from files, with no trust switch. The state's QMDB root must be recomputed from an exported tree, and the coordinator ruled that FMT_03_TOMBSTONE (`N42QMDB\x03`) is the only accepted form. n42-26 read only FMT_01 (`\x01`) and gov5's leaf-form FMT_02 (`\x02`). This is the first CP1 item and the one that lets n42-26 join the replay-data round (chain at ~14.57M blocks, ~140M slots).

## Design

- The reader streams straight into `QmdbLeafTree`, the split tree the node already runs on. A sealed twig is kept as its frozen leaf root plus 256 bytes of bits, the open twig as a heap, and live entries in the key index. At no point is the full slot log (`QmdbCompatTree`, ~4 GB of heaps at 63M slots) materialised.
- Records are collected per twig. Live and dead-with-payload slots are hashed with `hash_leaf`, and a tombstone contributes its leaf hash. Batches of 256 twigs are folded to their leaf roots on all cores, then pushed with their live entries. A kind-3 record is pushed as a sealed twig on its leaf root with zero bits.
- Nothing is trusted except the dead leaf hashes and dead-twig leaf roots, which the recomputed root commits to. The result must equal the header's root. Binding that root to `header(H+1).stateRoot` under a verified Commit QC is the caller's job (next CP1 item).
- Refusals:
  - a magic other than `\x03`, so FMT_01 and FMT_02 are refused;
  - entry count ≠ next slot;
  - a non-contiguous slot;
  - an unknown kind;
  - a value over 16 MiB;
  - a kind-3 record that is not one whole twig inside the log (off a twig start, count ≠ 2048, or past the end);
  - more or fewer tombstone records than the header says (kind 3 counts once);
  - a Blake3 trailer mismatch;
  - trailing bytes;
  - a duplicate live key;
  - a root mismatch.
- `LeafTreeBuilder` gained `push_live_in_pushed_twig`, so a stream can interleave twigs and their live entries. `push_live` keeps its "all twigs first" check for the leaf-form path. The builder no longer reserves the header's twig count unbounded, but at most 2^20 entries, so a lying header fails on its records and not on an allocation.
- Naming: n42-26's `PORTABLE_SNAPSHOT_MAGIC_V2` constants were the leaf-form magic `\x02`. They are renamed `PORTABLE_SNAPSHOT_MAGIC_LEAF_FORM`, so they cannot be confused with the draft's former "v2" (`\x03`). The new constant is `FMT03_MAGIC`.

## Tests (`crates/n42-twig-core/src/qmdb_leaf_tree/fmt03/tests.rs`)

- **All four rs vectors match byte for byte:** sha256, size, root, chain id, genesis, block number and hash, next slot, the live count, and the record counts by kind. The four cases are:
  - a hollow kind-3 twig;
  - tombstones across a twig boundary;
  - an open partial twig;
  - an open twig with no live slot (tombstones, never kind 3).
  The imported tree's leaf form reads back to the same root, and a write moves the root.
- **Refusals of altered streams:**
  - a flipped byte (digest);
  - a resealed wrong tombstone hash, live value, or dead-twig root (root);
  - a live slot relabelled kind 0 (root);
  - kind 4;
  - a slot out of order;
  - the header tombstone count ±1;
  - a trailing byte;
  - truncation;
  - magics `\x01` and `\x02`;
  - a kind-3 count of 2047;
  - a kind-3 record running past the log.
- A synthetic lazily generated stream round-trips (root computed, written, re-read and checked; a wrong root is refused).

## Scale (ignored test `fmt03_import_scale`, release, CPUs 128-191)

The stream is synthetic with the replay chain's ratio: 1/16 of slots live, 1/8 of full twigs dead.

| slots | live | twigs | time | RSS growth |
| --- | --- | --- | --- | --- |
| 20M | 1.09M | 9,766 | 6.0 s | +173 MiB |
| 140M | 7.66M | 68,360 | 42.2 s | +1,297 MiB |

The time includes generating the stream. A real 4-5 GB file read from disk adds I/O. So the ~140M-slot import is about a minute and ~1.3 GiB, against hours for range catch-up.

## Status and next

- [x] FMT_03 streaming reader + rs vectors + refusals + scale measurement.
- [ ] Anchor and bundle checks (`n42-cp1-bundle/1`): Commit QC for H+1 under the genesis set, the header chain, root equals `header(H+1).stateRoot`, the chain id and genesis, a non-empty datadir refused.
- [ ] Wire it into `n42-init-snapshot`, without `N42_GOV5_*` on P1, plus the state dump checked row by row against the tree.
- [ ] Floor ≥ q+2 from the highest verified QC/TC view in the bundle, plus the start log.
- [ ] Section 7: `n42_lowestAvailableBlock`, error -32010, and no dummy headers served.
