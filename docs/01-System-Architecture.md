# System Architecture

产品路线与协议边界见 [总体结构、三条路线与性能基线](04-Product-Lines-and-Performance.md)；下文记录现有组件架构。

## Executive summary

N42 is a high-performance blockchain node that combines:

- HotStuff-2 style BFT consensus
- reth-backed EVM execution
- a libp2p-based validator network
- a QUIC-based mobile verifier side channel
- a default QMDB-style binary twig state-proof backend
- optional asynchronous ZK proof generation

The system is intentionally split into an on-critical-path validator plane and an off-critical-path verification plane.

## Runtime composition

```mermaid
flowchart LR
    CLI["bin/n42-node main()"]
    CLI --> BOOT["Bootstrap and config"]
    BOOT --> RETH["reth node components"]
    BOOT --> CONS["ConsensusEngine"]
    BOOT --> NET["NetworkService"]
    BOOT --> ORCH["ConsensusOrchestrator"]
    BOOT --> HUB["ShardedStarHub"]
    BOOT --> MBR["MobileVerificationBridge"]
    BOOT --> RPC["JSON-RPC server"]
    BOOT -->|"default: N42_TWIG"| TREE["QMDB-style ShardedTwig"]
    BOOT -->|"N42_ZK_PROOF=1"| ZK["ProofScheduler"]
    BOOT --> REWARD["MobileRewardManager"]
    BOOT --> STAKE["StakingManager"]
    BOOT --> ADMIN["Admin Channel (mpsc)"]

    ORCH --> CONS
    ORCH --> NET
    ORCH --> RETH
    ORCH -->|"execution-validated StateDiff"| TREE
    ORCH --> ZK
    ORCH --> MBR
    ORCH --> STAKE
    RPC --> ADMIN
    ADMIN --> ORCH
```

## Major planes

### 1. Consensus plane

Purpose:

- elect leader
- propose blocks
- collect votes and timeout certificates
- finalize commits

Primary code:

- [`crates/n42-consensus/src/`](crates/n42-consensus/src)
- [`crates/n42-node/src/orchestrator/`](crates/n42-node/src/orchestrator)

### 2. Execution plane

Purpose:

- build payloads through reth integration
- import committed blocks
- optionally generate execution witness and compact execution output
- derive state diffs for QMDB/LtHash and mobile verification

Primary code:

- [`crates/n42-execution/src/`](crates/n42-execution/src)
- [`crates/n42-node/src/payload.rs`](crates/n42-node/src/payload.rs)
- [`crates/n42-node/src/orchestrator/execution_bridge.rs`](crates/n42-node/src/orchestrator/execution_bridge.rs)

### 3. P2P validator network plane

Purpose:

- consensus message dissemination
- block announcement and direct block delivery
- transaction forwarding to leader
- state sync and peer management

Primary code:

- [`crates/n42-network/src/service.rs`](crates/n42-network/src/service.rs)
- [`crates/n42-network/src/transport.rs`](crates/n42-network/src/transport.rs)

### 4. Mobile verification plane

Purpose:

- push verification packets to phones
- collect signed receipts
- aggregate attestation state
- feed reward accounting

Primary code:

- [`crates/n42-network/src/mobile/star_hub.rs`](crates/n42-network/src/mobile/star_hub.rs)
- [`crates/n42-node/src/mobile_bridge.rs`](crates/n42-node/src/mobile_bridge.rs)
- [`crates/n42-mobile/src/`](crates/n42-mobile/src)

### 5. Proof and state proof plane

Purpose:

- maintain the QMDB-style binary twig root and proofs
- generate and store asynchronous ZK proofs
- expose proof queries via RPC

Primary code:

- [`crates/n42-twig-core/src/`](../crates/n42-twig-core/src)
- [`crates/n42-jmt/src/twig.rs`](../crates/n42-jmt/src/twig.rs)
- [`crates/n42-zkproof/src/`](../crates/n42-zkproof/src)

> **当前状态树选择**：`N42_TWIG` 未设置时默认启用 QMDB 风格的 16-shard
> binary twig；`N42_JMT=1` 是显式选择的 reserve SBMT 路径。PR #22 之后，tree
> diff 仅在 execution acceptance 后按 committed view 顺序应用。目标 follower
> commitment 规则是 QMDB root + LtHash summary；Rust 的 LtHash 与 proposal/header
> wiring 尚未完成，详见
> [`follower-validation-modes.md`](follower-validation-modes.md)，不得把该目标能力写成
> 已经上线。

### 6. Staking plane

Purpose:

- track validator stake deposits and registrations
- resolve BLS pubkey → staker EVM address for reward distribution
- manage cooldown period and pending returns

Primary code:

- [`crates/n42-node/src/staking.rs`](crates/n42-node/src/staking.rs)
- Orchestrator: `scan_committed_block()` on each block commit
- Execution bridge: staked pubkey resolution for reward address mapping

## Process-level architecture

```mermaid
flowchart TD
    subgraph Node["IDC Node Process"]
        A["CLI/bootstrap"]
        B["ConsensusEngine"]
        C["ConsensusOrchestrator"]
        D["NetworkService"]
        E["StarHub shards"]
        F["MobileVerificationBridge"]
        G["RPC server"]
        H["reth engine API"]
        I["QMDB-style ShardedTwig"]
        J["ZK scheduler"]
        K["Reward manager"]
        L["StakingManager"]
        M["Admin channel"]
    end

    subgraph Phones["Mobile verifiers"]
        P1["Phone verifier runtime"]
        P2["FFI / simulator"]
    end

    A --> C
    C --> B
    C --> D
    C --> H
    C --> I
    C --> J
    C --> L
    E --> F
    F --> K
    K --> L
    G --> M --> C
    G --> F
    P1 --> E
    P2 --> E
```

## Critical-path versus non-critical-path work

### Critical path

- proposal creation
- proposal validation
- consensus vote and commit rounds
- block import/finalization

### Off critical path

- mobile packet dispatch
- mobile receipt aggregation
- mobile rewards
- QMDB binary twig background updates
- ZK proof generation
- many observability and persistence tasks

This split matters operationally: a failure in mobile verification should not prevent consensus progress unless the implementation incorrectly couples the two.

## Production wiring audit (2026-07-12)

Each module's end-to-end integration status: constructed in `main.rs` → events connected → RPC exposed.

| Module | Status | Activation | Key callsite |
|--------|--------|-----------|-------------|
| ConsensusEngine | ✅ Wired | always | `main.rs:948` → orchestrator select! |
| N42Consensus (reth adapter) | ✅ Wired | always | `components.rs:92` → reth node builder |
| NetworkService (GossipSub) | ✅ Wired | always | `main.rs:770` |
| StarHub + MobileBridge | ✅ Wired | always | `main.rs:815,891` → critical tasks |
| MobileRewardManager | ✅ Wired | always | `main.rs:863` → `execution_bridge:232` → EIP-4895 withdrawals |
| StakingManager | ✅ Wired | always | `main.rs:528` → block scan + reward address resolve |
| Crash Recovery | ✅ Wired | always | `main.rs:440` → `ConsensusEngine::with_recovered_state` |
| ZK ProofScheduler | ✅ Wired | `N42_ZK_PROOF=1` | `main.rs:535` → `consensus_loop:413` → `on_block_committed` |
| Validator Reconfig RPC | ✅ Wired | always | `main.rs:515` → admin channel → orchestrator select! |
| QMDB binary twig (`ShardedTwig`) | ✅ Wired | default (`N42_TWIG` unset/on) | `main.rs` → `with_twig()` → execution-validated, ordered `apply_diff` worker |
| Reserve SBMT | ⚙️ Opt-in | `N42_JMT=1` | `main.rs` → `with_jmt()`; disabled when twig is selected |
| Parallel EVM | ❌ Parked | — | `n42-parallel-evm` is REVM-only; the `N42_PARALLEL_EVM` switch was removed at the evm2 migration (devlog-186) |

### Open issues

1. **Parallel EVM 已搁置**：`n42-parallel-evm` 仅支持 revm，evm2 迁移（devlog-186）时移出 workspace，`N42_PARALLEL_EVM` 开关随之删除，执行走 reth 标准串行路径。以下为搁置前的评估：Block-STM 在小块（< `N42_PARALLEL_THRESHOLD`，默认 8 tx）时回退顺序执行；devlog-28 评估 EVM 仅占 8s slot 约 5%，启用收益有限，仍是 opt-in。
2. **Admin RPC 无鉴权**：`proposeAddValidator`/`proposeRemoveValidator` 端点无权限控制，任何 RPC 客户端可调用（除非启用 `N42_ADMIN_TOKEN`）。
3. **Native follower R1 after a Syncing eager import: no R1 in that view (liveness); deferred by n42-52 2026-12-09.** The Round-1 vote waits for the eager import to report the block's parent (devlog-276). A follower eager import that returns Syncing/Accepted or an EL error is not resubmitted, so that node casts no R1 in the view; its R2 is still signed (an unknown parent is not judged). Safe; more than f such followers at once cost the view.
4. **Native: R2 without the block when the block journal is off (`N42_BLOCK_JOURNAL=0`): availability; decide whether a validator may run with the journal off (n42-52 inclined: config rule, not consensus code).** With the journal off a native validator signs Round 2 for a block it has not received (the normal R2 path; AM48's CommitVote-before-leaving path applies the same release condition by rule). Profile 1 refuses to start with the journal off. Recorded 2026-12-09 from the #167 review (N3).
5. **AM50 case 2 on native: checkable since AM50 1b (#172, devlog-280); residual marked locks bounded by n42-52's rule (decision 2026-12-09).** A native lock that is a commit QC over validator changes is written with its changes hash in the same record (`locked_qc.bin` extension v1, native only; AM50 1b FINAL sha256 c905a263…625f, source (b)), so the restart checks it (1c FINAL sha256 d97cc5d8…e309 (ii)). Source (a), the block journal, is not available on n42-26: the native validator changes are committed to by neither the payload nor the block hash. **Residual:** these locks restore marked unverified, and a marked node rejects every carrier of L:
   - a case-2 lock written before the upgrade (no hash), or restored from an unreadable extension (e.g. after a rollback; it keeps the never-FAIL flag), or still marked under d29f7f70 (that mark is lost at the upgrade; D2 is not retroactive). **For a pre-upgrade or unreadable-extension case-2 lock only a verified QC above L clears the mark**: the Decide source never fires for L's block after the restart, and n42-26 has no journal source;
   - a case-1 lock (the set of L's epoch unknown at restart) stays marked until that epoch is staged or entered.

   **Rule: marked + faulty validators ≤ f at any time.** A marked validator counts until it holds a **durable** lock above L: after its first Round-2 vote or commit above L. A higher QC adopted only in memory clears the mark only in memory; a restart before the next Round-2 vote marks L again.

   **Before a native network with real validators runs this code, a native cell with epochs and a set change must show a rolling restart under that rule (not done; c2bad591 has not run in any cell).**
6. **Next native wire version (protocol changes, not made in place):** the proposer signature over the whole proposal; **the block hash should commit to the validator changes** (today only `Proposal.validator_changes` and `Decide.validator_changes_hash` carry them, so no block-derived record can authenticate a commit QC's changes hash; AM50 1b source (a) would then work). Recorded 2026-12-09 (n42-52, AM50 1b).

7. **Swapped-justify buffer dedup (#171 follow-up, open).** `buffers_identical_proposal` treats a byte-identical copy as a duplicate of the kept entry even when the kept entry's justify was never checked; n42-52's note: record per buffered entry whether its justify was checked, or skip the dedup when the kept entry is unchecked. #171 review nits, same follow-up: the boundary test should enter V+1 via CommitQC(V) with justify qc(V) (not `advance_to_view`); move `refuse_failing_future_proposal`'s doc comment back onto it.
8. **Cutover pin 675a9448: the `locked_qc.view (w) > current_view (N)` save-error case is not verified by a run at this pin.** It never occurred in N7. By code reading (`ConsensusSnapshot::validate`, persistence.rs:276-280 at 675a9448) the save validates before writing and refuses, so the file on disk stays the last valid snapshot and a restart loads it and is not refused. The chain-94 manual states it as code reading, not as tested (re-check 2026-12-10, /data/n42-build/mxpin2/launcher-check-final/manual-claims-675a9448.txt).
9. **Queued AM48 / AM50 main work (not cutover pins; beside feature work):** AM48 step 4 B+ (single-sender carriers only), step 5 V14-1 step N, the injector acceptance cell once all three clients have 1.2-1.5 (its scope includes item 12: a persisted-but-abandoned LockedQC block, reth + QMDB unwind, stateRoot equal to the committee afterwards; needs a hook dropping the QC broadcast after the local FCU), and the native cell with epochs + a set change + a rolling restart required by item 5. Also: AM50 1c gap — nothing in production settles a carried epoch from a committed change (liveness only; a marked lock may stay marked), and the carried flag is only persisted with the lock (LOW-D).
10. **Chain-94 start from t-final-nowit (owner decision 2026-12-10):** gov5 members 0/1 start from a copy of t-final without the BlockWitness table (other 80 tables identical). n42-26 has no BlockWitness dependency (main cf730408, pin 675a9448: nothing reads or requests gov5 history witnesses; the launcher takes only `BUNDLE`). A keyless import rehearsal is not possible: the G4 bundle needs header(P+1) and its commit QC, and the pin `n42-init-snapshot` accepts only a full CP1 bundle on Profile 1. The first import of a nowit-derived bundle is the live H1 import of members 5/6: check init rc 0, head 14,741,720 (`0xfa10f1a2…`), stateRoot `0xb3db4d24…`, q = G4; otherwise the manual's fallback to t-final. Record: `/data/n42-build/release-chain94/nowit/n42-26-keyless-import-not-possible.md`.
11. **reth engine persistence backpressure stalls are reachable on main when the load outruns persistence (bench-only load levels; recorded 2026-12-11, n42-52 ruling: no action now).** With `--engine.persistence-threshold 0` the engine tree stops draining engine messages while a persistence run is in progress and the canonical-to-persisted gap reaches `--engine.persistence-backpressure-threshold` (reth `crates/engine/tree/src/tree/mod.rs` `should_backpressure`). Mechanism and measurements: devlog-186 round BL (2026-11-22: node0 persists ~190k tx/s; 13–27 s commit gaps after 20M owner legs). Seen again in the E=1 perf legs at ~870k TPS (a > 40 s non-recovering stall after the flood; /data/n42-build/perf/n42-26/M2.md §c). Chain 94 runs at ~178 TPS, far below the persistence rate.
12. **Persisted-but-abandoned LockedQC block: reth + QMDB unwind not exercised (case B of the restart-edge repro, open; n42-52 ruling 2026-12-11).** On the pin 675a9448 the leader of view v+1 builds with FCU head = the LockedQC block N (execution_bridge.rs:555), so reth makes N canonical and persists it (threshold 0) before N commits. Repro on the pin with the frozen launcher flags (`/data/n42-build/matrix-n42-26/restart-edge/RESULT.md`): killing that leader after the FCU passes when N later commits (9/9) and with two members killed in the same view (5/5); the restart votes within one timeout. N could not be abandoned with kill faults (12 attempts): L2's Timeout carries QC(N) as its high QC, the Timeout repeats, and rejoining members fetch view certificates from L2, so the quorum always extends N. Still open: N abandoned after L2 persisted it (reth + QMDB must unwind to the committed chain, stateRoot equal to the committee afterwards). Needs a fault hook that drops the QC broadcast after the local FCU; it is in the scope of the pending injector acceptance cell (item 9). **Operator note until exercised: a 26 member that refuses canonical blocks after a crash is re-synced from a peer, never restarted with a lowered floor.**
13. **Lowered-lock gap on the pin: no re-pin (owner decision 2026-12-14).** On pin 675a9448 the durable lock (`locked_qc.bin`) and the vote journal are separate files, each checked only for its own integrity; the restart takes the higher lock copy by view. With both lock copies lowered to an older valid QC (a partial restore from a copy) and the journal intact, a member that commit-voted (V, B) honours a lock below V. The pin stays; the cutover runbook rules carry the gap: consensus state is never restored from a backup, snapshot or copy, whole or in part; a doubtful validator stays down and is rebuilt by sync from a peer; a rebuilt member keeps its journal and needs a bundle whose lock is at or above its last commit-voted view (if the start is refused, take a newer bundle; never delete the journal). The guard (refuse the start when lock.view < last_commit_voted_view, or when the two lock copies are at one view with different blocks) goes to main via `fix/lock-journal-guard`; `fix/lock-journal-guard-pin` is a record only (no build). Follow-up: journal the commit-voted block hash. Unsupported under the guard: consensus state from before cacc66e9 (2026-11-02) or migrated from a pre-v5 snapshot or an 8-byte vote log (rebuild by sync).
14. **Closed 2026-12-16 (main 6f8523ce, devlog-285): trusted ingest files against the sender's latest-state nonce; a gapped transaction goes to queued, a read error refuses the batch (`n42_ingest_state_nonce_errors_total`, ERROR at most once a minute).** **Pool wedge through the trusted batch ingest (liveness, scoped to "trusted ingest port enabled"; n42-52 ruling 2026-12-15: fix later, behind the plan-none marker merge).** `DirectPoolIngest::add_prevalidated` (`crates/n42-node/src/ingest.rs`) files every ingest transaction as pending with `state_nonce` = its own nonce. Once the pool reaches its limit, reth discards transactions; a sender left with a missing nonce keeps its later transactions as pending (never moved to queued, never re-evaluated because its account never changes, pending not lifetime-evicted), every build skips them, and the full pool refuses new transactions: no block carries transactions again. RPC `eth_sendRawTransaction` and p2p gossip go through the validator with the real state nonce and recover on their own, but with the ingest port on they can push the pool to its limit (the ingest high-water gate bounds only ingest's own share), so an outsider with RPC access can trigger it. The pin's n7 launcher sets neither `N42_INGEST_PORT` nor `N42_INJECT_PORT` (nor `N42_INGEST_BIND`), so the pin is not exposed. Seen in the perf track-B legs with `N42_INGEST_HIGH_WATER=2000000`; mechanism and fix options: `/data/n42-build/perf/n42-26/POOL-WEDGE-NOTE-20261215.md` (planned fix: ingest transactions filed with the real state nonce so gaps go to queued).
15. **Inbound consensus-lane overflow drops a block body that is never fetched again (liveness plus a persistent EL-head/consensus split on the affected member; triggerable by one authorized peer, a bound validator or a trusted peer, on the pin; n42-52 rulings 2026-12-16).** `NetworkService::emit_event` (`crates/n42-network/src/service.rs`) sends consensus messages and block data to the consensus channel (2048); when it is full they go to `pending_reliable_events`, and `push_bounded_backlog` drops the newest event once that backlog also holds 2048 (`MAX_PENDING_RELIABLE_EVENTS`), without regard to kind. Only inbound peer events are affected (local commit notifications do not use this queue). If the dropped event is a block body, the member never fetches it again: every later block is answered `Syncing` (missing parent), the retained-data import after the ExecutionReady deadline does not hold the body, consensus keeps committing on `Decide` (`N42_COMMIT_STATE: Committed … execution_ready=false`) while the EL head stays put, and the member stops voting (import-gated vote). No wrong block is accepted. Recovery (2026-12-16): in the perf leg TB15 (190k-tx bodies; range catch-up in observe mode because that genesis is not Profile 1) a plain restart did NOT recover the member: catch-up stopped `CaughtUp` at 355 below the network head and the member stayed behind. On the pin under Profile 1 (range catch-up in enforce mode; test cell, empty blocks, fresh test keys) a member that lost bodies recovered by itself: a 3 s lane drop was refilled by the hash fetch within 30 ms, a 60 s drop by range catch-up in 2.1 s. A plain restart after a 5/50/500-block gap reached the head in about 1/2.2/3.5 s, with the first vote above the journal (n7 runbook §14; bound 500 blocks, small blocks). The pin 675a9448 has the same `emit_event` / `push_bounded_backlog` and capacities. Seen in perf track-B legs (single box, a follower on 12 cores, empty blocks at ~55 views/s overflowed it; leg e1TB11-1 node6 stalled at block 12483). One peer can fill it: on the direct consensus stream (`handle_gov5_hotstuff_direct_event`) a message is checked only for peer authorization and decoding (plus the AM36 field range on later main; not on the pin) and is queued with no signature check and no per-peer limit. Test `one_peer_fills_the_consensus_lane_and_a_later_honest_message_is_dropped` (perf `1cee4969`; pin branch `test/issue15-reach-pin` `7651852e` off 675a9448): with the consumer not draining, one peer sends 500 garbage messages and 6000 decodable future-view proposals with a signature that is not the proposer's, 16 in flight; all 6500 are handled in ~1.3 s, garbage is refused at decode, exactly 4096 proposals are queued (channel + backlog), 1904 are dropped, and a later message from a second, honest peer is dropped as the newest. In-window flood on a running pin member (Profile 1, unbound like n7, one fresh peer id, 60 s, proposals for the views just above the committed one; test `issue15_in_window_flood_against_a_live_member`, `f93d576d` on `test/issue15-reach-pin`): (A) with a QC signature that is not a curve point, 220,750 messages (3,679/s) were all refused cheaply with no effect on voting, but each wrote one WARN line (47 MB of log in 2.5 min from one peer); (B) with a well-formed signature from the wrong key, 94,951 messages (1,583/s) overflowed the lane 6,504 times, and the target member cast 1 Round-1 and 5 commit votes in 49 commits (before: 39/47 of 48). It fell up to 13 blocks behind, its own leader view timed out, and it recovered about 30 s after the flood. One unauthenticated peer silences one member for as long as it floods. Three such members exceed f=2 (not run). On n7 the R7 runbook rule (consensus ports reachable only from the members) is what prevents it. With f=2 of 7, three stalled members halt the chain. Fix direction: a committed block whose body is missing is fetched by hash from peers until it is held (never given up while consensus is ahead of the EL head), and the queue drops by kind (never block data for a view at or above the committed one); before the queue, verify the proposer's signature (or at least proposer == leader(view)) and bound each peer's in-flight messages and rate; give each peer its own share of the backlog so one peer cannot displace another's messages. Refused or invalid inbound messages are logged per peer at a limited rate (a counter plus one line per interval), never one line per message. Gap note against the common rs design: `/data/n42-build/perf/n42-26/GAP-NOTE-issue15-flood.md`.
16. **Rollback to the pin after the journal-open marker (operations; fix/plan-none-marker, 2026-12-16).** (Superseded by devlog-308: every start that may sign marks `vote_log.bin`; there is no rollback after one start.) From the marker merge on, a start with no vote journal and no floor (plan `None`, journal `Missing`) writes a 40-byte journal-open marker into `vote_log.bin`; pin 675a9448 refuses that length at start ("invalid vote log length 40"), so such a datadir cannot be rolled back to the pin, and it must not be edited or truncated: the member is rebuilt by sync under R5. n7 members do not write it (the first start carries FLOOR, later starts find the journal Present), so an n7 upgrade keeps the 8-32-byte journal and rollback stays a plain restart; the operator checks the file size (8/16/24/32) before a rollback (n7 runbook §15).

## Shared state objects

### `SharedConsensusState`

Acts as the main cross-subsystem read/write bridge:

- latest committed QC
- attestation state
- authorized mobile verifiers
- equivocation log
- QMDB twig root/version metadata
- reserve SBMT root/version metadata when selected
- ZK latest-proof metadata
- committed-block broadcast channel
- admin command channel (validator reconfig)

### `AttestationStore`

Durable storage for:

- aggregated mobile attestations
- verifier registry bitfield mapping
- reward tracking continuity

### `ConsensusSnapshot`

Persistent recovery payload for:

- current view
- locked QC
- last committed QC
- consecutive timeout count
- staged epoch transition
- committed block count

## Architectural strengths

- clear separation between consensus engine and runtime orchestration
- strong modularization between validator network and mobile network
- room for scaling through background tasks, channel splits, and direct paths
- test harnesses exist at both crate and end-to-end levels

17. **gossipsub sends IDONTWANT before the blacklist check (flood ruling 2026-12-16; phase 1 on `feat/p1-connection-allowlist`).** In gossipsub 0.50 (rust-libp2p 6348a0be) an arriving message first goes into the duplicate cache (`behaviour.rs:1984`, never removed) and, when larger than 1024 B (n42 Profile-1 config), triggers an IDONTWANT broadcast (`:1952-1974`), both before the blacklist check (`message_is_valid`, `:1848`, called at `:1978`; unscored, `peer_score.rs:735`). A blacklisted peer can therefore still make honest peers suppress their copies of a message it sent first. Phase 1 does not rely on the blacklist: a Profile-1 validator refuses non-configured peers at the connection (`allow_block_list`, devlog-284), so they get no stream at all. Open (phase 2, one cross-client spec): a configured peer (byzantine member or compromised relay) flooding; carried certificate fields outside the signing root; a signed hello. Relays forward forged-signature messages until relay verify-before-forward lands. Phase-2 residual size (one box, shared CPUs; `/data/n42-build/perf/n42-26/ALLOWLIST-FLOOD-SWEEP-20261216.md`): a configured relay forwarding about 1.6k forged msg/s moves nothing; about 3k/s costs each validator about 1.6 cores and gives the first slow view (1.6 s); 3.6-3.9k/s (the relay's own cap at about 1.5 cores) gives single view timeouts (6-7 s), no lane overflow, no halt. Ruling 2026-12-16: relay verify-before-forward is needed before any relay faces the public network, not before the allowlist merges. The validators' per-message rejection WARN (363 MB in the sweep) is rate-limited to one line per 10 s per kind on `feat/p1-connection-allowlist`. Open, recorded by the second review (2026-12-16):
    - Pending inbound connections are unbounded. The allowlist refuses after the handshake, so a handshake flood costs CPU and memory before the refusal. `with_max_pending_incoming` is the candidate, but no safe number is stated yet: the cap is shared by honest and flooding dialers, so under a flood it can delay members' reconnects. Phase 2 needs a measurement.
    - `N42_P2P_KEY` is checked only as "set". An inline hex key gets a WARN at start (`read_secret_hex`); the runbook must say "@file outside the datadir, mode 0600".
18. **Committed head: a pending commit whose header never reaches the node (fix/committed-head-pending, devlog-286; n42-52 ruling 2026-12-17).** A verified commit that cannot be placed against C (header or links missing) is held pending: votes and proposals wait, and an ERROR each minute names it. Absence is never conflict evidence: a flag comes only from a decided relation (two verified commits on hash-checked links), so an entry on another fork whose header never arrives keeps this member waiting without a flag. Follow-up: fetch the header chain of a pending entry by hash from peers (hash-checked, bounded, rate-limited, never from an unlisted peer once the allowlist is on) so the relation can be decided.
19. **Committed head: follow-ups from the delta review (2026-12-17, not blocking).**
    - Seed sources below C are checked with one 1024-read walk; a conflict deeper than that is only an INFO line. Make it the resumable walk.
    - The 200 ms re-check timer is rebuilt on every orchestrator loop pass (`orchestrator/mod.rs` around 5604-5611), so steady traffic keeps resetting it. Arm it once.
    - `admit_commit` gives each call a fresh 1024-read budget, so one retry over 64 pending entries can read up to 64×1024 headers. Share one budget per retry.
    - With several ready start sources, admit them in ascending view order, so that C never visits a fork block before the flag is written. Today the flag is written in either order (test `start_sources_that_both_extend_the_start_c_but_conflict_record_the_divergence`).

## Architectural friction points

- multiple optional subsystems are wired through one bootstrap path, making startup dense
- some state is shared by side effects across async tasks, which increases coupling risk
- security-sensitive mobile authorization spans `star_hub`, `mobile_bridge`, `consensus_state`, and `rpc`
- release readiness depends heavily on cross-module invariants rather than a single enforcement layer
- QMDB/LtHash proposal commitments and the explicit full-replay mode are not yet wired; see `follower-validation-modes.md`
- `n42-parallel-evm` is parked (REVM-only, excluded from the workspace since the evm2 migration)
- admin RPC endpoints (`proposeAddValidator`/`proposeRemoveValidator`) lack authentication
