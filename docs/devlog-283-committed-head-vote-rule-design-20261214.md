# devlog-283: committed-head vote rule, n42-26 design note (2026-12-14, before code)

Ruling (coordinator, 2026-12-14), for main only; R5 covers the pin.
- **The rule.** Every vote must extend the committed head read from the chain's own QC-backed marker. This covers
  Round-1, Round-2, a leader's proposal, and every held, deferred or re-sent form.
- **Unresolved ancestry waits** and is re-checked. It never passes by default, and a wait never becomes an allow by
  timer. Timeouts are not gated.
- No wire change and no flag day. Client-neutral note: audit-notes/committed-head-vote-rule-gov5-29b7c270e.md.

## Committed-head marker C (`committed_head.bin`, beside `vote_log.bin`)
- **Content.** Block hash, height, view and the CommitQC itself (bincode), behind a magic and a blake3 checksum. A
  reader re-verifies the QC against the validator set of its epoch.
- **Write.** Temp file, fsync, rename, then directory fsync.
- **Writers.** Only these two:
  - The engine's commit step, at commit time, through the vote-log journal trait so the engine stays pure. That is
    `advance_durable_lock_on_commit`, called from `process_decide` (decision.rs:231) and from the leader's own
    CommitQC (voting.rs:437).
  - CP1 init, from the verified anchor CommitQC.
- **Never a writer.** reth's finalized tag is never copied into the marker. That tag has several writers: finalize,
  the start-up forkchoice tags and the CP1 anchor.
- **Height is monotone.** A lower or equal commit does not rewrite the marker.
- **Ahead of the executed chain after a crash: fine.** The marker names a committed block, and ancestry below it
  waits until the block is imported.
- **Missing or unverifiable on a chain with blocks: wait.** It recovers only from a verified CommitQC for a block the
  node holds (a network Decide, or the next header's embedded QC). It is allow only when the chain itself is at
  genesis.
- **Runbook.** The marker is consensus state: never restored, deleted or edited. It goes on the list beside
  `vote_log.bin`, `locked_qc.bin` and `view_entry.bin`.

## Verdict (resolver injected by the orchestrator; the engine stays pure)
- `CommittedHeadResolver::verdict(block, parent) -> Allow | Refuse | Wait`. The orchestrator implements it over the
  marker plus reth headers (provider reads) and the engine's imported/checked parent maps.
- **Allow:**
  - the block is C;
  - or it is at or below h_C and is the canonical block at its height;
  - or it is above h_C and its walk down to h_C reaches C.
- **Refuse:**
  - it is at or below h_C and not that canonical block;
  - or the walk reaches another block at h_C.
- **Wait:**
  - any missing link;
  - the walk is longer than the bound (the imported window);
  - the marker is missing or unverifiable;
  - "unknown".
- **Counters.** `n42_committed_head_refuse_total` and `..._wait_total` are kept separately, with a log line per
  refusal.
- **Re-check.** A waiting vote is held (one per phase per view). It is re-checked on block imported, header known,
  block checked and marker advanced. It is released only by running the full vote path again, and a view change
  drops it. There is no timer release.

## Gated sites
- Round-1:
  - `send_vote` (proposal.rs:763);
  - the deferred vote (`deferred_vote_is_safe`, proposal.rs:989);
  - rejoin's standing-proposal vote (rejoin.rs:159).
- Round-2:
  - the follower's CommitVote (proposal.rs:689);
  - its held re-entry after own execution (~proposal.rs:891);
  - the leader's self-commit vote (voting.rs:230).
- Proposal:
  - `on_block_ready` (proposal.rs:130);
  - the reservation (propose_gate.rs:198, checked before the record is journalled).
- Re-sent votes:
  - 26 has no vote re-send from the journal after a restart: `vote_log.bin` holds watermarks only, never vote
    bodies.
  - The in-memory byte-identical re-send (`pending_vote_resend`, orchestrator mod.rs:2864) runs the verdict again
    and is dropped on Refuse or Wait.
- Local commit: a Decide or CommitQC whose block refuses against C is not committed locally (the view still
  follows). A verified conflicting CommitQC already goes to the safety halt.

## Points added after the design review (coordinator, 2026-12-14)
1. **First start after the upgrade, and a fleet-wide restart.** With no marker on a chain with blocks, the node
   waits. Recovery from the node's own store works without the network.
   - **Profile 1.** Every header may embed a CommitQC (B1, `profile1_header.rs:529`). It names an ancestor of that
     header, not necessarily block n.
   - **Seeding at start.** The node walks back from its stored head, through at most the imported window. It seeds
     the marker from the highest embedded QC that meets three conditions:
     - it verifies as a CommitQC (`verify_h2_v4_sync_anchor`: H2-v4 COMMIT message, zero changes hash, 2f+1 of the
       QC epoch's set);
     - it names a block the node holds;
     - that block is canonical in the node's chain.
   - **Other sources.** The snapshot's `last_committed_qc` and a commit-domain `locked_qc.bin` count too when they
     verify the same way.
   - **Never.** A PrepareQC (vote domain) never seeds, nor does a QC naming a block the node lacks.
   - So a full-fleet restart on Profile 1 recovers.
   - **Native / non-Profile-1 profiles.** Headers carry no CommitQC. Only the snapshot's committed QC can seed. If it
     does not verify, the upgrade is **rolling-only** there: upgrade one member at a time and let each see a commit
     before the next. The operator section must say so.
2. **A marker write failure is fail-closed.** If the marker cannot be written at commit, the node stops voting, as
   on a vote-journal write failure. It never continues on the old marker.
3. **Same height, different hash.** A commit at h_C whose block is not C goes to the safety halt; it is not "lower or
   equal, ignored". A lower commit is ignored only when it is the canonical block at its height. Otherwise it also
   halts.
4. **Validator set for re-verification at read.**
   - Profile 1: the fixed genesis set (AM5), always available.
   - Native: the epoch manager restored from the consensus snapshot and epoch schedule (`epoch_schedule.rs`),
     resolved for the QC's epoch with no fallback.
   - Set not available → wait.
5. **"At or below h_C and canonical → allow"** uses reth's canonical hash only at heights at or below the marker,
   never above it. Above h_C only the walk to C counts.

## What still trails (misfit 2)
- With the marker written at commit time, C no longer waits for the off-loop finalize forkchoice update.
- What still trails is execution. On Profile 1 the committed block's execution is deferred one block, and a
  marker-ahead-of-chain block may not be imported yet. Votes whose walk needs that block's header wait until it is
  known. Its header is normally known from the proposal flow, so this is rare.

## Tests planned
- The R2 shape: record lost, operator floor, a sibling of C proposed. Expect no Round-1, Round-2 or proposal.
- Refuse and wait counted apart.
- A wait released by the import event, and no release by time.
- A marker missing on a chain with blocks → wait; at genesis → allow.
- A marker ahead of the executed chain.
- Monotone writes.
- The re-send dropped on refuse.
- A 7-member cell with one member lagging by more than one block still commits every view.
- Second review before merge (vote path).

## Implementation log

### Step 1 (c7f1f34b, 2026-12-14)
- The marker is written at every commit through
  `VoteLogWriter::record_committed_head`, as `committed_head.bin`:
  - format: `"N42C" | blake3 | bincode(CommitQC)`;
  - write: tmp file, fdatasync, rename, directory fsync.
- Monotone by view, in the engine and on disk.
- A failed write sets a sticky flag: no Round-1 vote, no CommitVote and no
  proposal afterwards.

### Step 2a (2026-12-16): the verdict
- `n42_consensus::committed_head::verdict(marker, chain, block, parent,
  max_walk)` is a pure function over `ChainView::link(hash) -> (parent,
  height)`.
- **Deviation from point 5.** "At or below h_C and canonical" became "at or
  below h_C and an ancestor of C", found by walking parent links down from C.
  - The ancestry of C is the committed chain by definition.
  - Only links are needed. Their source is the native header registry and its
    durable store (`remembered_gov5_native_header`).
  - Correction (step 3). I first wrote that reth's canonical index cannot be
    asked by height because a Profile-1 hash is not reth's hash. That is
    wrong: reth's canonical hash index carries the Profile-1 hashes, which the
    start-up header sweep in main.rs looks up in the native registry. The
    deviation stands on the coordinator's condition (2) instead: no link is
    looked up by height in a store an unverified import could have written.
- A block not stored yet is placed by the parent its proposal names.
- A link whose height disagrees with its child's waits; it is never taken.
- Every walk is bounded by `max_walk` (over the bound: wait).
- `CommittedHeadResolver` is the engine trait; `AllowAll` is the resolver of
  an engine without the rule.

### Next
- **Step 2b.** The orchestrator's resolver:
  - links from the native header registry/store, plus the engine's
    checked/imported parents for blocks not yet stored;
  - marker load and verification of the CommitQC against the set of its epoch
    (Profile 1: the fixed set);
  - seeding at start from the highest embedded CommitQC on the stored chain
    (point 1);
  - `marker advanced` events.
- **Step 3.** The gated sites, the held waiting vote with its re-check
  events, and the counters.

### Step 2b (2026-12-16): the resolver (consensus-service `committed_head_resolver`)
- **Marker load.** `load_marker` and `verified_marker` read the marker file and
  verify its CommitQC against the set (zero changes hash, under the node's
  signing profile).
  - Missing on a chain with blocks, unreadable, or not verifying →
    `Unavailable` (wait).
  - Missing at genesis → `Genesis` (allow).
- **Links.** `HashBoundLinks` looks headers up by hash only. A header is a link
  only if its encoding hashes to the hash asked for and decodes as a native
  header. Production source: `gov5_native_header_rlp` (registry, then the
  durable store).
  - Coordinator condition (2): every link is hash-bound to its child, and
    every walk is hash-linked to C's block hash. A header written under a
    foreign key, as an unverified import could, is a miss, not a link (test
    `links_are_hash_bound_to_the_hash_asked_for`).
- **Bound.** `MAX_WALK` = 1024 blocks. That is 64 imported blocks above C plus a
  lagging member's ancestry.
  - Coordinator condition (1): a missing header or a longer walk is a wait,
    never an allow or a refuse.
  - It resolves when the header arrives (proposal flow, import, or a range
    pull; all land in the same registry/store) or when C advances and
    shortens the walk (test
    `missing_headers_and_long_walks_wait_and_resolve_later`).
- **Monotone.** `MarkerResolver::advance(hash, view)` only moves up; the first
  commit replaces an unavailable marker.
- **Not yet wired:**
  - seeding at start from the highest embedded CommitQC (point 1; step 2c);
  - the engine hook and gated sites (step 3).

### Before 2c: what verified C a member holds when it has no marker (coordinator question, 2026-12-16)

**Rule for 2c.** C = the highest of the candidates below that verifies as a
CommitQC: commit domain, zero changes hash, a quorum of the genesis set (P1,
AM5), checked with `verify_h2_v4_sync_anchor` (h2_finality.rs:148). Never from
a height, the applied head, reth's finalized tag, or a vote-domain QC. The
seed is written as the marker, and the first commit after start moves it on.
Candidates:
1. The marker (`committed_head.bin`).
2. The consensus snapshot's `last_committed_qc` (persistence.rs:147, written
   by `save_consensus_state`/`save_shutdown_state`, state_mgmt.rs:162/178/199).
3. `locked_qc.bin` (persistence.rs:902-911), only when it verifies in the
   commit domain. After a commit the durable lock advances to that CommitQC
   (`advance_durable_lock_on_commit`, state_machine.rs:1394); a PrepareQC lock
   is vote domain and is skipped.
4. CP1 start: `cp1-anchor.json` `anchor_qc` (cp1_anchor.rs:56). It was
   verified by the init (`check_anchor`, cp1.rs:328: commit domain, zero
   changes hash, genesis set, names P+1 or later, headers linked). At start
   it is read only when bound to the node's snapshot
   (`read_bound_anchor_qc`, cp1_anchor.rs:168; main.rs:4915-4931), and is
   re-verified before use.
5. The CommitQC embedded in stored Profile-1 headers (B1). It was checked at
   intake (profile1_header.rs:529-556, commit domain against the genesis set)
   and is re-verified at seed time. Only headers reached by a hash-linked walk
   from the stored head within `MAX_WALK` count. Sources:
   - the durable native header store (native_header_store.rs: every canonical
     block, plus the bundle's P-255..P written by the init,
     init_snapshot_main.rs:433-441).

**Bundle-imported member (chain 94, pivot P ≥ 14,741,720), first start, no
journal.** It holds:
- candidate 4, if its record carries `anchor_qc`; records written before that
  rule do not;
- always candidate 5: the CommitQCs embedded in headers P-255..P, i.e.
  committed ancestors of P.

So C is the anchor block Q (P+1 or later), or at worst the highest committed
block named inside the bundle's headers.
- **Caveat.** The init stores headers above P only in memory
  (init_snapshot_main.rs:733). If C = Q, Q's header is durable only after
  import. With Q = P+1 that is the CP1 next-block import at start (rule 4,
  before anything else uses the head), so it resolves at start.
- **Q > P+1.** If the chain-94 bundle's anchor names a block above P+1, 2c
  appends the bundle-verified headers P+1..Q to the native store at seed time;
  otherwise votes wait for them (range pull).
- **Open for the coordinator:** Q of the chain-94 bundle (I do not open
  t-final).

**Upgrade in place (ran the pin for N blocks, restarts on the new binary).**
It holds:
- candidate 2: the snapshot is written at shutdown and periodically;
- candidate 3 when its last R2 followed a commit;
- always candidate 5: every block it made canonical has its header in the
  durable store, and most embed a CommitQC.

So C is at most a few views behind its last commit. A fleet-wide restart
therefore has a verified C on every member: no deadlock. Members may hold
different Cs; all are committed blocks of one chain, so a proposal extending
the highest QC passes on each (lagging headers wait for a range pull).

**What still waits forever** (excluded only by the operator runbook): a
Profile-1 member with no marker, snapshot, lock, anchor record or stored
headers but with blocks in reth (consensus files deleted). On native profiles
only candidate 2 exists, hence rolling upgrade only (point 1).

**2c tests:**
- seed from each candidate;
- a vote-domain lock is skipped;
- an unverifiable candidate is skipped and the next highest wins;
- a bundle-start datadir with only embedded QCs seeds;
- a pin datadir (no marker) seeds from its snapshot or headers and commits
  in a 7-member cell after a full restart.

### Step 2c (2026-12-16): the seed at start (`committed_head_resolver::seed_marker`)
- **Read-only (coordinator condition 3).** The seed reads its inputs and
  writes nothing. The marker file is written by the first commit of this run
  (step 1's writer; the engine's marker view starts at 0, so that commit
  writes).
- **Candidates**, as listed in "Before 2c":
  - marker (unreadable → skipped);
  - snapshot `last_committed_qc`;
  - `locked_qc.bin`;
  - CP1 `anchor_qc`;
  - embedded header QCs.
  Engine-form QCs are checked with `verify_commit_qc_with_profile(.., ZERO,
  H2V4(identity))`. A vote-domain lock fails that check and is skipped
  (condition 1; test `a_vote_domain_lock_never_stands_in_for_c`).
- **Embedded QCs (condition 2).** The walk goes down from the stored head
  over hash-bound links, at most `MAX_WALK` headers. A carried QC counts only
  if the block it certifies is on that walk. It is verified with
  `verify_h2_v4_sync_anchor` (highest view first; stop at the first that
  verifies). C is the certified block, not the carrier (test
  `an_embedded_qc_seeds_the_block_it_certifies_on_the_walk`).
- **Choice.** C is the highest verified candidate (test
  `the_highest_verified_candidate_wins`).
- **Nothing verified (condition 4).** On a chain with blocks: `Unavailable`
  (wait), an ERROR line and gauge `n42_committed_head_seed_unavailable` = 1.
  Never genesis. An empty chain is `Genesis` (test
  `no_verified_source_on_a_chain_with_blocks_waits`).
- **CP1, Q = P+1 or P+k.** gov5 export: Q in P+1..P+256
  (snapshotjoin/export.go:344, anchor.go:44/63); mxpin2-N7 had Q = P+1.
  - `VerifiedAnchor::above_next` keeps the verified headers P+2..=Q. The init
    appends them to the durable native header store with the pivot and its
    ancestors.
  - P+1 is still stored by its import at start, as before; the CP1 restart
    test that relies on P+1 being absent after init is unchanged.
  - Tests: `a_cp1_anchor_seeds_q_at_p_plus_one_and_at_p_plus_k` (k = 1 and 7:
    C = Q; until Q's header is held, votes wait; then a child of Q is
    allowed); cp1 `above_next` = [5, 6] for Q = P+3 and empty for Q = P+1.
- **Not yet wired.** Gathering the inputs at start (main.rs) and installing the
  resolver in the engine are step 3, with the gated sites.

### Step 3 (2026-12-16): the gated sites (engine) and the start-up wiring
- **Engine** (`protocol/committed_head_gate.rs`).
  - `committed_head: Arc<dyn CommittedHeadResolver>` (default `AllowAll`),
    set with `set_committed_head_resolver`.
  - `committed_head_gate(site, view, block, held)` returns allow / refuse
    (counted in `n42_committed_head_refuse_total{site,reason}`, WARN line) or
    wait (`n42_committed_head_wait_total{site,reason}`, the vote held).
- **Sites:**
  - `send_vote`: every Round-1 path ends there (immediate, import-gated
    release, rejoin). The gate sits after the existing checks and before the
    vote-log record, so a refused or waiting vote leaves no watermark.
  - `process_prepare_qc`: the follower's CommitVote, after the
    own-execution/durability holds, so their re-entry is gated too.
  - `cast_leader_commit_self_vote`: the leader's own CommitVote.
  - `may_propose`: the pre-build query, the reservation and the seal
    permit. It uses `child_verdict(lock block)`, since a leader's block
    extends its lock's block. A refusal or a wait proposes nothing in that
    attempt (`ProposeRefusal::CommittedHead`); the next build attempt asks
    again.
  - The orchestrator's in-memory vote re-send runs the verdict again and is
    dropped unless it allows (`n42_committed_head_resend_dropped_total`).
- **Held wait.** One vote is held at a time; a view change drops it.
  `recheck_committed_head` runs its vote path again, with every other check.
  It is called after an import and after a check (engine). The orchestrator
  also calls it on a 200 ms tick while a vote is held, because headers can
  land on paths that send the engine no event. A re-check only re-evaluates
  the verdict; time never releases a vote.
- **Marker advance.** After a successful marker write, the engine calls
  `resolver.advance` (monotone).
- **Start (main.rs, Profile-1 H2-v4 participants).** `SeedInputs` is filled
  from:
  - `committed_head.bin`;
  - the snapshot's last CommitQC (view > 0);
  - `locked_qc.bin`;
  - the bound CP1 anchor QC;
  - the durable head `(consensus_head_number, consensus_head_hash)`.
  Then `seed_marker` → `MarkerResolver` over `native_header_links()` →
  `with_committed_head_resolver`. Other profiles keep `AllowAll` (native:
  rolling upgrade only, point 1; not wired yet).
- **Not done.** Local-commit refusal of a Decide whose block refuses against
  C: a verified CommitQC conflicting with C already goes to the safety halt,
  so it is left as is.
- **Tests:**
  - engine: `test_committed_head_refuse_withholds_the_round1_vote_for_good`,
    `test_committed_head_wait_holds_the_round1_vote_until_the_verdict_allows`
    (also: a view change drops it), `test_committed_head_gates_the_commit_vote`,
    `test_committed_head_gates_the_proposal`;
  - verdict: `a_new_block_must_extend_the_head`.
- **Next.** A 7-member Profile-1 cell restarted on this build over pin-era
  data (no marker, so the upgrade-in-place seed) must commit every view; one
  member lagging by more than one block must not stall it. Then CI and the
  second review.

### Step 3 cell (2026-12-16): 7-member Profile-1 cell, pin-era data with no marker
Script: /data/n42-build/perf/n42-26/p1restart/chv-cell.sh.
- **First run (cde2ea04): stalled.**
  - Every Round-1 vote waited with `head_unknown` (m0: 230 holds in 60 s);
    heads stayed at 2214.
  - Cause: `HashBoundLinks` decoded only gov5 native headers. Profile-1
    headers have 24 elements and failed that decode, so C's header (seeded
    from the snapshot CommitQC, view 2391) never resolved. For the same
    reason the embedded-QC walk found nothing.
  - Fix: decode as a Profile-1 header first, then as a gov5 header. Test
    `profile1_headers_are_links` on the V1 vector.
- **After the fix**, 0 ERROR, 0 refused and 0 held in every phase:
  1. Upgrade in place (seed source `snapshot_last_committed_qc`, view 2391):
     2214 → 2273 in 60 s.
  2. Full restart, 7 markers written by commits (source `marker`, view
     2539): → 2321.
  3. m6 stopped for 40 s, then restarted (lagging about 35 blocks): the cell
     kept committing (2354 → 2413) and m6 rejoined at 2414 (its seed: marker,
     view 2591).

### Second review fixes (2026-12-16, 641b6576)
Review note: `/data/n42-build/audit-notes/n42-26-committed-head-vote-rule-review-opus-2026-12-16.md`.

1. **Finding 1 (coordinator blocker): a rebuilt node.**
   - `Marker::Genesis` allows only a first block: height 1, or a child of
     the genesis lock (`B256::ZERO`). Anything higher waits
     (`no_commit_yet`).
   - A block above height 1 that becomes known (engine import or check
     event, `note_block`) closes Genesis to Unavailable.
   - While the resolver has no C, every newly known block re-seeds it from
     the commit-domain-verified CommitQCs embedded on the walk down from
     that block (`embedded_commit`, shared with the start seed).
   - A verified Decide sets C through `advance`.
2. **Finding 4: divergence halt.** `advance` checks that the new commit
   extends C (the same verdict function).
   - Refuse: `Marker::Diverged`, an ERROR line, gauge
     `n42_committed_head_diverged`; every gated vote and proposal is refused
     until a restart.
   - Missing links: the quorum-verified commit is taken, with a WARN.
3. **Finding 3: the built block.** `on_block_ready` checks the built block
   against C on the lock's block before the reservation.
4. **Finding 5: waits that return.**
   - A vote re-send whose verdict waits stays queued for the next re-send
     time; a refusal still drops it.
   - The Profile-1 held vote (import-gated release, rejoin revisit) is
     released by the re-check: test added.
   - Unavailable re-seeds on new blocks (item 1).
5. **Tests.**
   - Real engine with the real resolver
     (`orchestrator/tests/committed_head_engine.rs`): empty datadir, 50
     synced blocks; a proposal for a sibling of block 40 gets no vote before
     a verified C. After a verified CommitQC, a block off the committed
     chain is refused and block 46 gets the vote. Negative control: without
     the resolver the sibling gets the vote.
   - Conflicting commit → Diverged.
   - Re-seed and Genesis close.
   - Profile-1 held vote via import-gated release and rejoin.
   - Leader commit-vote gate.

### Cells (2026-12-16, 641b6576)
Cell scripts: `/data/n42-build/perf/n42-26/p1fresh/`.

- **Fresh genesis** (`chv-cell2.sh`): 7 members from empty datadirs, chain
  4391, test keys.
  1. Start: 36 blocks in 60 s, 0 ERROR, 0 held, 0 refused.
  2. m6 stopped, datadir wiped, restarted. It adopted a verified commit at
     start (view 52), which gave it C, and cast its first vote at view 57.
     The cell kept committing (105).
  3. m4, m5 and m6 down for 45 s (no quorum, repeated view timeouts; 6
     timeouts on m0), then restarted: the cell recovered (180). 0 ERROR,
     0 diverged.
- **CP1 bundle start** (`cp1-cell.sh`; gov5's export `bundle-q1` of this
  chain: P=112, Q=113, anchor view 135).
  - m6 was wiped and initialised with `n42-init-snapshot --bundle` (rc 0).
  - It started beside m0-m5 (head ~188) and seeded C from `cp1_anchor_qc`
    (block 113, view 135).
  - In 90 s: 72 votes, 90 commits, 0 held, 0 refused, 0 ERROR, 0 timeouts.
    The first commit wrote `committed_head.bin`.
  - Q > P+1: gov5's exporter cannot produce it (P is the applied head,
    depth 1). The importer side is covered by the fixture test at Q=P+7.
- **CP1 bundle start, pin-tool shape** (gov5 `bundle-pin`, written by the
  pin exporter `n42-reth-state-dump-3fc75ccb`, no `next-block.rlp`: the
  chain-94 G4 shape; P=698, Q=699, anchor view 740).
  - Init rc 0; C was seeded from `cp1_anchor_qc` (view 740).
  - In 90 s: 70 votes, 91 commits, 0 held, 0 refused, 0 ERROR; the marker
    was written.

### Delta review fixes (2026-12-16)
Delta review of 9ec3a915..641b6576: OK to merge with notes. Two fixes came
before the sha request, on one theme: the rule's guarantee must not depend
on anything outside the rule.

**A. Genesis is not decidable while the store has blocks.**
- Before: Genesis closed only on the engine's import and check events.
- Range sync sends the engine no import event. `range_block_imported`
  (`orchestrator/range_import.rs:468`) only updates the catch-up state and
  `note_committed_block`, so a store filled by range sync left Genesis
  open. A rebuilt node whose lock is the genesis QC could then vote for a
  sibling of committed block 1.
- Now `MarkerResolver::with_store_head` gets the execution store's head
  (`best_block_number`, `block_hash`; wired in `main.rs`). At every verdict
  under Genesis, a store head above 0 does one of two things:
  - it re-seeds from the CommitQCs embedded on the walk down from the head;
  - with none found, it closes Genesis to Unavailable (WARN).
- Test `a_height_one_sibling_gets_no_vote_while_the_store_has_blocks`
  uses the real engine and resolver.
  - The store holds 50 blocks; the engine got no import event for them.
  - A proposal and import arrive for a height-1 sibling: no vote, the vote
    is held.
  - Negative control: the same run without the store check votes once
    (the old Genesis rule).

**B. A divergence survives a restart.**
- New `CommittedHeadResolver::admit_commit` (default `Extends`) runs
  before the engine writes the marker for a verified commit.
- Conflict, in this order:
  1. The resolver writes `committed_head.DIVERGED.json` beside the marker
     (temp file, fsync, rename, directory fsync). It records both hashes,
     heights and views, the reason, and the CommitQC as bincode hex.
  2. The marker becomes `Diverged` and an ERROR is logged.
  3. The engine does not write the marker, so C stays on disk.
- A start that finds the flag comes up Diverged:
  - ERROR at start, then one ERROR a minute at the gated sites;
  - gauge `n42_committed_head_diverged` = 1 from the first scrape;
  - this lasts until an operator removes the flag;
  - an unreadable or damaged flag still halts.
- Undecidable (links missing): the quorum-verified commit is taken, now
  at ERROR with both heights and counted in
  `n42_committed_head_undecidable_commits_total`.
- `advance` no longer decides anything; it only moves C up after the
  marker write.
- Tests:
  - `a_divergence_survives_a_restart` (real engine, FileVoteLog). Decide 60
    on block 45, then a verified Decide 61 on a sibling of block 44. The
    marker file stays (60, block 45) and the flag holds both sides. A later
    commit does not lift the halt. A restart from the flag refuses; a
    damaged flag halts; only removing the flag lifts the halt.
  - `an_undecidable_commit_is_taken_and_reported`.

**Recorded, not changed now:** re-seeding (start seed, `note_block`, store
head) verifies embedded CommitQCs against the initial validator set only.
After an epoch change with a new set, those QCs fail verification and the
node waits for a live verified Decide instead (fail-closed). A set
resolved by epoch is the follow-up.

Checks:
- n42-consensus-service lib: 610 passed, 7 ignored;
- n42-consensus: all pass;
- clippy (three crates, all targets): clean.

### On main, and the fail-closed store read (2026-12-16)
- f6925084 was fast-forwarded to main on the coordinator's approval:
  Profile 1 only, and in no pin set until the real-data baseline. Code
  commits in the range: c7f1f34b, 3771779f, a7c5abfb, 6428040a, ddd2f9a6,
  cde2ea04, 9ec3a915, 641b6576, f6925084.
- Follow-up fix: in `close_genesis_if_store_has_blocks`, a store head that
  cannot be read (`None`) left the marker at Genesis, which failed open. It
  now goes to Unavailable with a WARN. A truly empty store reads `Some((0,
  hash))` and keeps Genesis. Test: `an_unreadable_store_head_closes_genesis`.
- Runbook draft line (for the version that carries the rule; the
  coordinator rules on it): "`committed_head.DIVERGED.json` beside
  `committed_head.bin` means this validator saw a verified commit that
  conflicts with its committed head and has stopped voting. Do not delete
  it to restart voting. Only the coordinator may authorise removing it, and
  only after three checks:
  1. the flag's two blocks and the CommitQC are compared with the canonical
     chain of at least f+1 other validators;
  2. the cause is identified (this node's store or marker, or real
     divergence);
  3. a copy of the flag and the node's log is kept.
  If this node's own data is wrong, rebuild the datadir and remove the flag;
  if the divergence is real, keep every validator halted and escalate."
