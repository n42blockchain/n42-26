# devlog-260: CP1 bundle `next-block.rlp` importer (2026-12-08)

The CP1 next-block amendment (gov5 draft 4, ruled by n42-52 on 2026-12-08,
`/data/n42-build/proposals/cp1-next-block-draft4.md`): a `n42-cp1-bundle/1`
bundle MAY carry block P+1 in full, so a cold start no longer needs a peer that
still holds P+1 (the "tail holder").

## Design decisions

- **Placement: stored non-canonical, executed at start (rule 4, second
  option, as gov5).** A canonical copy written by the init would read as
  already known and never execute. The init stores the verified bytes as
  `cp1-next-block.rlp` in the node data directory (beside `cp1-anchor.json`,
  written before the record so the record still marks a complete init); the
  node imports it at start through the normal authorized catch-up import
  (`import_h2_v4_catchup_block`), the path a block fetched from a peer takes.
- **Commit-covered.** The block is accepted only as the header P+1 the anchor
  Commit QC certifies (the QC names P+1 or a descendant linked down to it), so
  the import passes `commit_covered = true`: P+1 becomes reth's head and the
  execution-validated floor, as a fetched committed P+1 does.
- **Execution is checked later (rule 3).** P+1's own result is checked by
  header(P+2) when P+2 imports, as in any deferred import; nothing new is
  added for it.
- **When the stored copy is removed** (review of #148):
  - imported: kept until reth holds P+1 persisted (`BlockJournal::is_persisted`,
    hash compared, checked at most once a second from the loop), then
    removed. reth persists asynchronously after the FCU; a crash before
    that restarts at P and must find the copy again. Without a
    persisted-chain view the copy waits for the next start;
  - the head is not P (a restart already past P, or another head): skipped
    and removed;
  - refused (new_payload not Valid, or the FCU fails): removed, the peer
    paths supply P+1 (reth holds no stored, unexecuted P+1);
  - **halted node: kept (the one exception).** A halted node changes
    nothing; its next start that is not halted imports the copy. Removing
    it would only force that start back onto a tail holder;
  - the record does not bind to the node's snapshot (the anchor QC was not
    adopted for an error): not imported, removed, with a warning.
- **Unlisted file is ignored, with a warning line.** A `next-block.rlp` the
  manifest does not list is not part of the bundle, like any unlisted file; a listed one must exist
  and match its sha256 (`check_manifest`, unchanged) and then pass rule 2, or
  the whole bundle is refused. No fallback.
- **The record format is unchanged.** `cp1-anchor.json` already carries
  `next_block_hash` (hash of header P+1); the start binds the stored block to
  it. No new field, so `deny_unknown_fields` readers are unaffected.

## Implementation

- `bin/n42-node/src/cp1.rs`: `NEXT_BLOCK`, `check_next_block` and
  `check_next_block_bytes` (rule 2 (a)-(e)): `decode_profile1_block_rlp`
  (the bodies_by_range/2 and gossip decoder) enforces the Ethereum
  transactions trie root (b), the gov5 rewards root against
  `withdrawalsRoot` (d), an empty verifier list and no fifth element (e); the
  wire has no ommers slot and the anchor check already holds `ommersHash` to
  zero (c); the block hash must equal `next-header.rlp`'s (a).
  `VerifiedBundle::next_block`. Run in `verify_bundle`, before anything is
  written.
- `bin/n42-node/src/cp1_anchor.rs`: `CP1_NEXT_BLOCK_FILE`,
  `write_next_block` (tmp, fsync, rename), `Cp1Anchor::read_next_block`
  (bounded at 256 MiB, decodes again, requires number P+1, hash
  `next_block_hash`, parent hash(P)).
- `bin/n42-node/src/init_snapshot_main.rs`: one line on what the bundle
  carries, stores the file, refuses a node dir that already holds it.
- `bin/n42-node/src/main.rs`: on a Profile-1 start with a record, reads the
  stored block and hands it to the orchestrator (`with_cp1_next_block`); a
  copy that fails the checks is removed with a warning.
- `crates/n42-consensus-service/src/orchestrator/mod.rs`:
  `import_cp1_next_block`, called in `run` after the AM35 journal replay and
  before the start-up committed head and forkchoice tags are published.
  Metric `n42_cp1_next_block_total{outcome=imported|failed|skipped}`.

## Tests and acceptance

- Fixture (`cp1/tests.rs`): with and without the file; unlisted ignored;
  listed but missing or altered (sha256); (a) block P+2 or P instead of P+1;
  (b) a transaction the tx root does not hold; (d) a reward the rewards root
  does not hold; (e) a verifier, a fifth element; a missing body element.
  Fixture headers now commit to gov5's empty rewards root.
- gov5's shared vector v2 (n42-gov5 a5021717,
  `bin/n42-node/testdata/cp1_next_block_vector_v2.json`, sha256
  86692c45…33df, byte-exact copy): verify, an altered transaction refused,
  and `cp1_init` stores the block and `read_next_block` returns it.
- Orchestrator (`tests/cp1_next_block.rs`): executed and made the head,
  once, the copy kept until the persisted chain holds P+1 and then removed;
  without a persisted-chain view the copy waits; a restart with the head at
  P+1 and a head that is not P skip and remove; a refused payload and a
  Valid payload whose FCU fails leave the head at P and remove the copy; a
  halted node imports nothing and keeps the copy.
- **End to end on the release binaries** (`scripts/cp1-next-block-e2e.sh`):
  init from the vector's bundle, then a keyless follower with no peers.
  Block 5 executes from the bundle at start and becomes the head; its 3 tx
  hashes and receipts (status 1) are served; the execution result the node
  filed for P+1 equals header P+2's `expected_p1_execution` (QMDB state root
  0x569a73c5…5194, receipts root 0xacb05c96…22d4, bloom, gas 281520,
  requests hash e3b0c442…). A restart then finds the head past P, leaves no
  stored copy and still serves P+1. RESULT PASS (run dir in the PR).

## Status and next

- Done: import, rule 2 checks, rule 4 placement, vector acceptance.
- Not in this change: the exporter writing `next-block.rlp` (rule 5), the
  devnet gate (cold start of every member, tail holders stopped), and n42-rs's
  generator cases once published.
