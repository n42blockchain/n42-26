# devlog-280: AM50 1b — case 2 checkable from the hash persisted with L (2026-12-09)

Branch `feat/am50-1b-case2` from main d29f7f70 (#170). Rulings cited:

- AM50 1b FINAL sha256 `c905a263d95851a17bdfc1ad890b830474d6b70745aa08a2aaa4cb01900d625f`
- AM50 1c FINAL sha256 `d97cc5d8fd9418bae8b75da33b19efe28d23f0428a46719044595c39440ee309`
- n42-52's ruling on the `locked_qc.bin` extension (conditions 1-5, below).

## 1. Design decisions

### Source (a), the block journal, is not available on n42-26

1b names two sources for the changes hash of a native commit-domain lock:

- (a) a journalled block whose recomputed hash equals `L.block_hash`;
- (b) the hash persisted in the same record as L.

`blocks.journal` frames hold `{block_hash, parent_hash, number, view, native_header, block_data}`. The native validator changes live only in `Proposal.validator_changes` and `Decide.validator_changes_hash`. Neither the payload nor the block hash commits to them, so no journalled block can authenticate a commit QC's changes hash. Only (b) is implemented. "The block hash should commit to the validator changes" is recorded as a next-wire-version item in docs/01 open issues (item 6).

### Format: an extension inside `locked_qc.bin`, not a side file

Layout: `"N42L" | blake3(payload) | payload`.

- Plain record: `payload = bincode(QC)`. This is the pin's layout.
- Native record: `payload = bincode(QC) ‖ "N42X" ‖ bincode(LockExtWire { version: 1, changes_hash: Option<B256>, unverified_at_restore: bool, epoch_carried: bool })`.
- The checksum covers the whole payload.
- The new reader finds the QC's end with `bincode::deserialize_from` over a cursor, then decodes the rest.
- The pin's reader (`bincode::deserialize`, bincode 1.3.3, which allows trailing bytes) reads the QC and ignores the rest.

One record means L and its hash, mark and carried flag are written and replaced together by the existing atomic rewrite: tmp, `sync_data`, rename, fsync of the directory. A side file would need its own pairing rule with L.

n42-52's conditions and how each is met:

1. **Profile 1 writes the old layout byte for byte; the extension is native only.**
   - `ConsensusEngine::durable_lock_ext` returns `None` off native, and `record_lock_ext(qc, None)` is the old encoder.
   - A Profile-1 engine reads an extension and ignores its fields (`apply_restored_lock_record` returns early off native).
   - `restored_lock_record_marked` still reports the mark, and the Profile-1 start guard (`refuse_profile1_unverified_restart`) refuses on it.
2. **Native rollback proven with the pin's real decoder.**
   - `testdata/am50-1b/locked_qc.bin` is the `ahead` fixture's QC with an extension (hash, marked, carried).
   - It was read by `persistence::load_durable_lock` in temporary worktrees at 675a9448 and at d29f7f70. A temporary test, not committed, compared it with the plain `ahead` record. Both printed `ROLLBACK-OK view=48 block_hash=0x0728a31c…8eb3 signers=[1,1,1,0]`.
   - The test file keeps a verbatim copy of the pin's decoder, run on the same file in CI.
3. **Atomic rewrites; the mark FIRST, then the entry of L.view + 1.**
   - `restore_restart_view` writes the mark (`persist_lock_mark(qc, true)?`) before `journal_view_entry`. A failed mark write refuses the start.
   - Only the node's durable lock is ever rewritten (`qc == durable_locked_qc`), so a rewrite never lowers or drops L.
4. **The mark is cleared only after a verified re-check, and durably before held use.**
   - In `recheck_unverified_at_restore` the verified branch for the lock first rewrites the record with the mark cleared. If that write fails, the lock stays marked and is retried at the next entry.
   - The same holds at restart: a marked record whose lock verifies there.
5. **Unknown extension version → unreadable.**
   - `RestoredLockExt::Unreadable` covers an unknown version, a missing tag or a truncated body. The QC is kept.
   - On native, L is restored unverified with no hash, and `check_restored_qc` turns an authoritative FAIL of that lock into Uncheckable. The unreadable extension may have held a carried flag, so the set cannot be called exact.
   - A WARN is logged.
   - A damaged frame (magic, checksum, QC) is still an error, as before.

### D1: the stale Decide never records

The coordinator agreed that D1 relies on source (b), not on recording the stale Decide. A verified Decide inserts its hash into `decided_changes_hashes`, and `advance_durable_lock_on_commit` writes it with the CommitQC as L. A leader's own CommitQC now inserts its hash too (voting.rs), as an authoritative source. At restart `authoritative_changes_hash` reads the decided map, then the hash persisted with exactly this lock. The tests write the record through the node's own writers and never fill the map by hand.

### D2 and LOW-D

- **D2.** At a later restart where L ≤ V, the restart view does not check L. A record that marks L (or has an unreadable extension) makes `restore_restart_view` check it anyway:
  - verified → the mark is cleared durably;
  - uncheckable → it stays marked;
  - failed → the start is refused.
- **LOW-D.** The extension carries `epoch_carried`: the set of L's view was not known exactly when the record was written. At restart `EpochManager::note_carried_epoch` marks that held epoch carried again. It has no effect under fixed membership or for an epoch not held.

### Item 6: the SAVE guard's `debug_assert`

The honest trigger: `record_lock` fails in `advance_durable_lock_on_commit`. The commit stands, the durable lock stays below it, and every snapshot is refused for `last_committed_qc.view > locked_qc.view`.

The assert was dropped for that check. It now covers only the AM48 1.5b invariant (lock not above the view), which no honest path breaks. The refusal still logs ERROR and counts `n42_am48_snapshot_save_refused_total`.

Returning the error from `advance_durable_lock_on_commit` was not chosen. The commit has already been applied, and a failed lock write is a disk error the next commit retries, so there is nothing to roll back.

### Item 5: strict range anchors

All three places that set a strict anchor (first-round block, status catch-up, `drive_range_catchup`) go through `note_committed_strict_anchor`, which skips a committed QC marked unverified at restore.

## 2. Implementation

- `n42-consensus`:
  - `vote_log.rs`: `DurableLockExt`, `RestoredLockExt`, `VoteLogWriter::record_lock_ext` (default: `record_lock`).
  - `restart_view.rs`: `restore_durable_lock_record`, `restored_lock_record_marked`, `apply_restored_lock_record`, `durable_lock_ext`, `authoritative_changes_hash`, `persist_lock_mark`, `check_restored_qc` (wrapper for condition 5) and `check_restored_qc_inputs`.
  - `state_machine.rs`: both lock writes go through `record_lock_ext`.
  - `voting.rs`: the leader's own CommitQC hash is recorded.
  - `epoch.rs`: `note_carried_epoch`.
- `n42-consensus-service`:
  - `persistence.rs`: `encode_durable_lock`, `load_durable_lock_record`, `decode_lock_ext`; `load_durable_lock` is unchanged for callers; the SAVE guard's `debug_assert` is narrowed (item 6).
  - `orchestrator/range_sync.rs`: the strict-anchor helper.
  - `orchestrator/mod.rs`: `restored_lock_record_marked`.
- `bin/n42-node`: reads the record once, hands it to the engine when a snapshot exists, and passes the mark to the Profile-1 guard.

## 3. Tests and mutations

`tests/am50_1b_lock_record.rs` exercises the real files: `FileVoteLog`, `load_durable_lock_record`, the entry journal, and the engine's restore as `bin/n42-node` runs it.

- Plain record = pin bytes for the four pin fixtures.
- The pin decoder reads the extended record.
- Unknown version, junk and truncated extensions read as Unreadable; a bad checksum is an error.
- Case 2:
  - verified from the persisted hash;
  - FAILED on an authoritative mismatch;
  - uncheckable without a hash (1b-ii).
- A verified Decide writes its hash: native writes the extension, H2-v4 writes pin bytes.
- The R2 lock write keeps the pin layout on H2-v4.
- An H2-v4 engine ignores the extension but reports the mark.
- The mark survives a second restart (D2).
- Crash between the mark and the entry: the start is refused, the mark is on disk, and the next start completes.
- A failed mark write refuses the start, with no entry written and L kept.
- The cleared mark is durable before held use; when that write fails the lock stays marked.
- The carried flag survives a restart (control: without it, the start is FAILED).
- An unreadable extension never FAILS (control: a plain record FAILS).

In `n42-consensus`, `test_leader_commit_writes_its_changes_hash_with_the_lock` covers the leader. In `n42-consensus-service`, `a_marked_committed_qc_is_no_strict_anchor` covers item 5.

Mutations, all caught after the test reshaping noted below:

| # | Mutation |
|---|---|
| M1 | mark written after the entry |
| M2 | no hash in the extension |
| M3 | condition-5 wrapper off |
| M4 | extension on every profile |
| M5 | carried flag ignored |
| M6 | D2 re-check off |
| M7 | clear not durable |
| M8 | mark ignored |
| M9 | leader hash not recorded |
| M10 | Profile 1 applies the extension |

## 4. Problems

- **M3 and M5 were first missed.** Without a hash, a native lock of another committee is Uncheckable anyway, so the tests never reached a FAIL.
  - The condition-5 test now uses a five-member committee's lock: its bitmap does not fit, which is a FAIL under an exact set.
  - The carried test persists the hash with L, so an exact set FAILS.
  - Both have controls.
- **M10 was missed.** A lock that verifies makes the carried flag irrelevant. The H2-v4 test now runs with an epoch length and adds a lock of another committee with the carried flag: Profile 1 must still FAIL it.
- **M9.** The leader's own R2 makes the prepare QC its durable lock in the same view, so the CommitQC is not rewritten there. The test asserts the extension the leader writes when its lock is below the view.
- **Rollback builds.** Running the pin and main trees into one target directory produced a spurious `n42-chainspec` error. Separate target directories fixed it.

## 5. Residual and follow-ups

- **1b-ii.** A lock written before this upgrade has no hash. A native case-2 lock from before the upgrade stays uncheckable, so it is marked, and a marked node rejects every carrier of L. Restart at most f such native validators at a time (docs/01 open issue 5).
- **Next wire version:** the block hash should commit to the validator changes, next to the proposer signature over the whole proposal (docs/01 open issue 6).
- The step-3 mini-cell gains case `refuse` (real start path):
  - (a) the restore corruption marker refuses;
  - (b) a Profile-1 `locked_qc.bin` marked by the native extension refuses through the Profile-1 guard;
  - (c) the same copy, unmarked, votes.

## 6. Review notes on #172 @ 769b4aad (independent review: APPROVE WITH NOTES)

### MEDIUM-1: condition 5 held at the first restart only
The mark rewrite at restart 1 saved a version-1 extension with no hash and `epoch_carried = false`. At restart 2 the record read as Present, so the D2 re-check could FAIL it (reproduced by the reviewer: "signers bitmap length mismatch").

Fix: a new field `never_fails` in the version-1 extension. It is set when the lock was restored from an unreadable extension, written with every rewrite of that lock, and read back into `lock_never_fails`. `epoch_carried = true` was not used, because `note_carried_epoch` has no effect with epochs disabled or under fixed membership, while condition 5 is categorical.

The checked-in extended record was regenerated. The pin decoder ignores trailing bytes, and the frozen pin copy (hash-checked) reads it in CI.

Residual: the rewrite replaces the newer version's bytes, so a node that rolls forward again reads `never_fails` instead of its own extension. This is conservative.

The test `an_unreadable_extension_never_fails_the_lock` now runs a second restart (L ≤ V, D2 re-check): it still does not FAIL, and the lock stays marked.

### LOW-1: a persisted hash must bind to L
`durable_lock_ext` now stores a hash from `decided_changes_hashes` only if L verifies under it, through `verify_commit_qc_with_profile`. That binds the hash to L's view, block and signers. A prepare-domain lock, or an entry for the same block from another QC, stores none.

The record's own hash for this exact QC is kept as read. It was verified when it was first written, and re-verifying it under a carried set could drop an authoritative hash.

New test `test_leader_commit_with_changes_persists_the_signed_hash`: a native leader commits a block with an Add change, its CommitQC's extension carries the signed non-zero hash, and a mismatched decided entry is not persisted.

### LOW-2
New test `a_marked_lock_that_verifies_at_restart_is_cleared_durably`: a marked record whose lock is above V verifies at restart. The view is repaired to L + 1 and the cleared mark is on disk.

### LOW-3
The real start path is checked by the mini-cell's `refuse` scenario:
- (a) the restore corruption marker refuses;
- (b) a Profile-1 record marked through the extension refuses through the P1 guard;
- (c) the same copy unmarked votes.

The unit tests stay.

### Docs
docs/01 issue 5 now reads: "do not restart more than f such validators before the restarted ones hold a lock above L". It also lists locks still marked under d29f7f70 and locks restored from an unreadable extension.

### Mutations
- The reviewer's X7 (restart clear off) and X8 (leader stores a zero hash): see the result below.
- New: N1 `never_fails` not persisted; N2 `never_fails` not applied; N3 hash persisted without verifying L.

Result: all five caught (X7 by the LOW-2 test; X8 and N3 by the leader test with changes; N1 and N2 by the second restart of the condition-5 test). The Profile-1 restart path is unchanged (the new code is native only), so the cell was not rerun.

## 7. n42-52 ruling F1 on #172: the version-1 layout

LockExt version 1 with five fields is accepted: `version`, `changes_hash`, `unverified_at_restore`, `epoch_carried`, `never_fails`.

The v1 layout is exactly these five fields from the first released commit. The branch-only four-field record (769b4aad) reads as Unreadable: its body ends one byte early, so the v1 decoder fails and condition 5 applies. Any later field = version 2.

docs/01 issue 5: n42-52 decides on the residual after its review. Until then the old sentence ("required follow-up (AM50 1b) before this code may run on any native network") stands. The residual text is kept beside it, marked "proposed".

Test `the_four_field_769b4aad_record_is_unreadable` pins the four-field claim:
- It frames L with the 769b4aad extension (version 1, hash, two flags, under one checksum).
- The record reads as Unreadable; the pin's decoder still reads the QC.
- On native the start completes: L is unverified at restore, not FAILED, although it is a lock that FAILS in a plain record.
- The WARN "extension is unreadable" is logged, and the rewrite is a five-field v1 record (marked, no hash, `never_fails`).

The WARN is captured by a minimal global `tracing` subscriber keyed by thread. A scoped one (`with_default`) lost the events when tests ran in parallel, because of tracing's callsite interest cache.

Mutations caught: the WARN removed; a decode error read as Absent.

## 8. Follow-up PR (feat/am50-1b-followup, after #172 merged at c2bad591)

### docs/01 issue 5: n42-52's decision
The residual replaces "not on any native network before AM50 1b", with four corrections:
1. "Holds a lock above L" means a **durable** lock: after the node's first Round-2 vote or commit above L. A higher QC adopted only in memory clears the mark only in memory, and a restart before the next R2 vote marks L again.
2. The bound is **marked + faulty validators ≤ f**, not "restarted ≤ f".
3. Case-1 locks (the set of L's epoch unknown at restart) also stay marked until that epoch is staged or entered.
4. For pre-upgrade or unreadable-extension case-2 locks, only a verified QC above L clears the mark: the Decide source never fires, and n42-26 has no journal source.

Added: before a native network with real validators runs this code, a native cell with epochs and a set change must show a rolling restart under that rule. This is not done; c2bad591 has not run in any cell.

### Small items
- **Torn-file test** `a_rewrite_killed_mid_write_keeps_the_old_record`: a child process (the test binary itself, under `prlimit --fsize=64`) rewrites `locked_qc.bin` and is killed by SIGXFSZ mid-write. The old record stays whole and is read back. An in-place rewrite leaves a torn file that fails its checksum: mutation T1 caught.
- **Pin text check:** extended to `durable_lock_path` (sha256 2460ac74…4c75, from 675a9448's text) and to the `DURABLE_LOCK_MAGIC` line of the frozen decoder.
- **`authoritative_changes_hash`:** now prefers the hash persisted with this exact QC over the block-keyed decided map. Test `am50_the_hash_bound_to_l_wins_over_a_block_keyed_decided_entry`: with the record's hash the restart verifies L despite a mismatched decided entry for the same block; without it, the decided entry is authoritative and FAILS. Mutation P1 (decided map first) caught.
- **Tests:** n42-consensus, n42-consensus-service, n42-node-bin and n42-primitives: 1442 passed, 0 failed. Clippy: workspace, all targets, `-D warnings`, clean.
